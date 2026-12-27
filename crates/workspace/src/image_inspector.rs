use crate::{ModalView, Workspace};
use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, ImageSource, ObjectFit,
    ScrollHandle, Size, StyledImage as _, WeakEntity, img, point, size,
};
use std::sync::Arc;
use ui::prelude::*;
use util::ResultExt as _;

type EncodePng = fn(&gpui::RenderImage) -> anyhow::Result<gpui::Image>;

const ZOOM_STEP: f32 = 1.5;

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    Fit(f32),
    Original(f32),
}

struct ImageLayout {
    viewport: Size<Pixels>,
    image: Size<Pixels>,
    scale: f32,
    has_original: bool,
    min_scale: f32,
    max_scale: f32,
}

impl ImageLayout {
    fn new(viewport: Size<Pixels>, original: Option<Size<Pixels>>, zoom: Zoom) -> Self {
        let native = original.unwrap_or(viewport);
        let fit = (viewport.width / native.width).min(viewport.height / native.height);
        let scale = match zoom {
            Zoom::Fit(factor) => fit * factor,
            Zoom::Original(factor) => factor,
        };
        Self {
            viewport,
            image: native.map(|length| length * scale),
            scale,
            has_original: original.is_some(),
            // Keep both fit and 1:1 reachable even for tiny icons or oversized images.
            min_scale: fit.min(1.) / 8.,
            max_scale: fit.max(1.) * 8.,
        }
    }

    fn scale_label(&self) -> String {
        if !self.has_original {
            // A document preview may be a lazy image source without decoded dimensions.
            format!("{:.2}×", self.scale)
        } else if self.scale < 0.01 {
            "<1%".to_owned()
        } else {
            format!("{:.0}%", self.scale * 100.)
        }
    }

    fn can_pan(&self) -> bool {
        self.image.width > self.viewport.width || self.image.height > self.viewport.height
    }

    fn centered_offset(&self) -> gpui::Point<Pixels> {
        point(
            (self.viewport.width - self.image.width).min(px(0.)) * 0.5,
            (self.viewport.height - self.image.height).min(px(0.)) * 0.5,
        )
    }
}

pub struct ImageInspector {
    source: ImageSource,
    title: SharedString,
    zoom: Zoom,
    originals: Vec<Arc<gpui::RenderImage>>,
    current: usize,
    encode_png: Option<EncodePng>,
    export_error: Option<SharedString>,
    drag: Option<(gpui::Point<Pixels>, gpui::Point<Pixels>)>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    close_focus: FocusHandle,
}

impl ImageInspector {
    pub fn open(
        workspace: &WeakEntity<Workspace>,
        source: ImageSource,
        title: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |_, cx| Self::new(source, title, cx));
            })
            .log_err();
    }

    /// The gallery is a snapshot of decoded pixels. It never fetches an adjacent
    /// image from disk or the network when the user switches between them.
    pub fn open_gallery(
        workspace: &WeakEntity<Workspace>,
        source: Arc<gpui::RenderImage>,
        mut images: Vec<Arc<gpui::RenderImage>>,
        title: SharedString,
        encode_png: EncodePng,
        window: &mut Window,
        cx: &mut App,
    ) {
        let current = images
            .iter()
            .position(|candidate| candidate.id == source.id)
            .unwrap_or_else(|| {
                let index = images.len();
                images.push(source.clone());
                index
            });
        workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |_, cx| {
                    let mut viewer = Self::new(source.into(), title, cx);
                    viewer.originals = images;
                    viewer.current = current;
                    viewer.encode_png = Some(encode_png);
                    viewer
                })
            })
            .log_err();
    }

    fn navigate(&mut self, forward: bool, cx: &mut Context<Self>) {
        let target = if forward {
            self.current.checked_add(1)
        } else {
            self.current.checked_sub(1)
        };
        if let Some(index) = target
            && let Some(image) = self.originals.get(index)
        {
            self.source = image.clone().into();
            self.current = index;
            self.reset_zoom(Zoom::Fit(1.), cx);
        }
    }

    fn export_current(&mut self, save: bool, cx: &mut Context<Self>) {
        let (Some(encode), Some(image)) =
            (self.encode_png, self.originals.get(self.current).cloned())
        else {
            return;
        };
        self.export_error = None;
        let destination = save.then(|| {
            cx.prompt_for_new_path(&std::env::home_dir().unwrap_or_default(), Some("image.png"))
        });
        cx.spawn(async move |this, cx| {
            let result = async {
                let path = if let Some(destination) = destination {
                    let Some(path) = destination.await?? else {
                        return Ok(());
                    };
                    Some(path)
                } else {
                    None
                };
                let encoded = cx
                    .background_spawn(async move {
                        let image = encode(&image)?;
                        if let Some(path) = path {
                            // A save dialog is not permission to follow a replaced link
                            // or overwrite a file created while encoding the preview.
                            use std::io::Write as _;
                            std::fs::File::create_new(path)?.write_all(image.bytes())?;
                            anyhow::Ok(None)
                        } else {
                            Ok(Some(image))
                        }
                    })
                    .await?;
                if let Some(image) = encoded {
                    cx.update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image)));
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    let action = if save {
                        ui::t("Failed to save")
                    } else {
                        ui::t("Copy image")
                    };
                    this.export_error = Some(format!("{action} · {error}").into());
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
    }

    fn toggle_original(&mut self, cx: &mut Context<Self>) {
        let zoom = if self.zoom == Zoom::Original(1.) {
            Zoom::Fit(1.)
        } else {
            Zoom::Original(1.)
        };
        self.reset_zoom(zoom, cx);
    }

    fn reset_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        self.zoom = zoom;
        self.drag = None;
        self.scroll.set_offset(Default::default());
        cx.notify();
    }

    fn new(source: ImageSource, title: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            source,
            title,
            zoom: Zoom::Fit(1.),
            originals: Vec::new(),
            current: 0,
            encode_png: None,
            export_error: None,
            drag: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle().tab_stop(true),
            close_focus: cx.focus_handle().tab_stop(true),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn zoom(&self) -> f32 {
        match self.zoom {
            Zoom::Fit(factor) | Zoom::Original(factor) => factor,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn gallery_position(&self) -> (usize, usize, bool) {
        (
            self.current,
            self.originals.len(),
            self.zoom == Zoom::Original(1.),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn scroll_offset(&self) -> gpui::Point<Pixels> {
        self.scroll.offset()
    }

    fn layout(&self, window: &Window) -> ImageLayout {
        let view = window.viewport_size();
        let viewport = size(
            (view.width * 0.90).clamp(px(1.), px(1200.)),
            (view.height * 0.68).max(px(1.)),
        );
        let original = self
            .originals
            .get(self.current)
            .map(|image| image.size(0))
            .filter(|size| size.width.0 > 0 && size.height.0 > 0)
            .map(|size| size.map(|length| px(length.0 as f32 / window.scale_factor())));
        ImageLayout::new(viewport, original, self.zoom)
    }

    fn zoom_by(&mut self, factor: f32, window: &Window, cx: &mut Context<Self>) {
        let old = self.layout(window);
        let scale = (old.scale * factor).clamp(old.min_scale, old.max_scale);
        let ratio = scale / old.scale;
        self.zoom = match self.zoom {
            Zoom::Fit(factor) => Zoom::Fit(factor * ratio),
            Zoom::Original(_) => Zoom::Original(scale),
        };
        self.drag = None;
        // Centered margins are not scrollable. Only scale the displacement from
        // the image center when an axis starts or stops overflowing.
        let offset = self.scroll.offset() - old.centered_offset();
        self.scroll
            .set_offset(self.layout(window).centered_offset() + offset * ratio);
        cx.notify();
    }

    fn focus_control(&self, backwards: bool, window: &mut Window, cx: &mut App) {
        // The modal and Close bound the tab group, so wrapping never focuses
        // the underlying workspace even briefly.
        if backwards {
            if !self.focus.is_focused(window) {
                window.focus_prev(cx);
            }
            if self.focus.is_focused(window) {
                window.focus(&self.close_focus, cx);
            }
        } else {
            if self.close_focus.is_focused(window) {
                window.focus(&self.focus, cx);
            }
            window.focus_next(cx);
        }
    }
}

impl Focusable for ImageInspector {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for ImageInspector {}
impl ModalView for ImageInspector {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Render for ImageInspector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Escape and Tab can be bound to workspace actions before a raw key listener runs.
        let handle = window.window_handle();
        let keys = cx.listener(move |this, event: &gpui::KeystrokeEvent, window, cx| {
            if window.window_handle() != handle || !this.focus.contains_focused(window, cx) {
                return;
            }
            let modifiers = event.keystroke.modifiers;
            match event.keystroke.key.as_str() {
                "escape" => cx.emit(DismissEvent),
                "tab" if !modifiers.control && !modifiers.platform && !modifiers.alt => {
                    this.focus_control(modifiers.shift, window, cx);
                }
                _ => return,
            }
            cx.stop_propagation();
        });
        window.use_keyed_state(("image-inspector-keys", cx.entity_id()), cx, |_, cx| {
            cx.intercept_keystrokes(keys)
        });
        let layout = self.layout(window);
        let Size { width, height } = layout.viewport;
        let can_pan = layout.can_pan();
        let label = layout.scale_label();
        let gallery = self.originals.len() > 1;
        let title = if gallery {
            format!(
                "{} · {} / {}",
                self.title,
                self.current + 1,
                self.originals.len()
            )
            .into()
        } else {
            self.title.clone()
        };
        v_flex()
            .w(width)
            .elevation_3(cx)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_group()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "+" | "=" => this.zoom_by(ZOOM_STEP, window, cx),
                    "-" => this.zoom_by(1. / ZOOM_STEP, window, cx),
                    "0" => this.reset_zoom(Zoom::Fit(1.), cx),
                    "1" if !this.originals.is_empty() => this.toggle_original(cx),
                    "left" if this.originals.len() > 1 => this.navigate(false, cx),
                    "right" if this.originals.len() > 1 => this.navigate(true, cx),
                    "c" if this.encode_png.is_some()
                        && (event.keystroke.modifiers.platform
                            || event.keystroke.modifiers.control) =>
                    {
                        this.export_current(false, cx)
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .flex_wrap()
                    .child(div().flex_1().min_w_0().child(Label::new(title).truncate()))
                    .when(gallery, |row| {
                        row.child(
                            IconButton::new("previous-image", IconName::ChevronLeft)
                                .tab_index(0isize)
                                .disabled(self.current == 0)
                                .aria_label(ui::t("Previous image"))
                                .tooltip(ui::Tooltip::text(ui::t("Previous image")))
                                .on_click(cx.listener(|this, _, _, cx| this.navigate(false, cx))),
                        )
                        .child(
                            IconButton::new("next-image", IconName::ChevronRight)
                                .tab_index(0isize)
                                .disabled(self.current + 1 >= self.originals.len())
                                .aria_label(ui::t("Next image"))
                                .tooltip(ui::Tooltip::text(ui::t("Next image")))
                                .on_click(cx.listener(|this, _, _, cx| this.navigate(true, cx))),
                        )
                    })
                    .when(self.encode_png.is_some(), |row| {
                        row.child(
                            IconButton::new("copy-image", IconName::Copy)
                                .tab_index(0isize)
                                .aria_label(ui::t("Copy image"))
                                .tooltip(ui::Tooltip::text(ui::t("Copy image")))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.export_current(false, cx)),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "save-preview-png".to_owned())
                                .child(
                                    IconButton::new("save-image", IconName::Download)
                                        .tab_index(0isize)
                                        .aria_label(ui::t("Save As…"))
                                        .tooltip(ui::Tooltip::text(format!(
                                            "{} PNG",
                                            ui::t("Save As…")
                                        )))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.export_current(true, cx)
                                        })),
                                ),
                        )
                        .child(
                            Button::new("image-original", "1:1")
                                .tab_index(0isize)
                                .aria_label(ui::t("Original size"))
                                .tooltip(ui::Tooltip::text(ui::t("Original size")))
                                .toggle_state(self.zoom == Zoom::Original(1.))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_original(cx))),
                        )
                    })
                    .child(
                        Button::new("reduce-image", "−")
                            .tab_index(0isize)
                            .disabled(layout.scale <= layout.min_scale)
                            .aria_label(ui::t("Zoom out"))
                            .tooltip(ui::Tooltip::text(ui::t("Zoom out")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.zoom_by(1. / ZOOM_STEP, window, cx)
                            })),
                    )
                    .child(
                        Button::new("fit-image", label.clone())
                            .tab_index(0isize)
                            .toggle_state(self.zoom == Zoom::Fit(1.))
                            .aria_label(format!("{} · {label}", ui::t("Fit to window")))
                            .tooltip(ui::Tooltip::text(ui::t("Fit to window")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.reset_zoom(Zoom::Fit(1.), cx)),
                            ),
                    )
                    .child(
                        IconButton::new("enlarge-image", IconName::Plus)
                            .tab_index(0isize)
                            .disabled(layout.scale >= layout.max_scale)
                            .aria_label(ui::t("Zoom in"))
                            .tooltip(ui::Tooltip::text(ui::t("Zoom in")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.zoom_by(ZOOM_STEP, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("close-image", IconName::Close)
                            .track_focus(&self.close_focus)
                            .aria_label(ui::t("Close"))
                            .tooltip(ui::Tooltip::text(ui::t("Close")))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .children(
                self.export_error
                    .clone()
                    .map(|error| Label::new(error).color(Color::Error).size(LabelSize::Small)),
            )
            .child(
                div()
                    .id("markdown-image-viewport")
                    .debug_selector(|| "inspector-viewport".into())
                    .w(width)
                    .h(height)
                    .overflow_scroll()
                    .track_scroll(&self.scroll)
                    .when(can_pan, |pane| {
                        pane.cursor(if self.drag.is_some() {
                            gpui::CursorStyle::ClosedHand
                        } else {
                            gpui::CursorStyle::OpenHand
                        })
                    })
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                            if event.click_count == 2 {
                                if this.zoom == Zoom::Fit(1.) {
                                    this.zoom_by(2., window, cx);
                                } else {
                                    this.reset_zoom(Zoom::Fit(1.), cx);
                                }
                            } else if can_pan {
                                this.drag = Some((event.position, this.scroll.offset()));
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                        if event.pressed_button != Some(gpui::MouseButton::Left) {
                            this.drag = None;
                            return;
                        }
                        if let Some((origin, offset)) = this.drag {
                            this.scroll.set_offset(offset + (event.position - origin));
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.drag = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_up_out(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.drag = None;
                            cx.notify();
                        }),
                    )
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, window, cx| {
                        if event.modifiers.control || event.modifiers.platform {
                            let delta = event.delta.pixel_delta(px(16.)).y;
                            this.zoom_by((1. + f32::from(delta) * 0.01).clamp(0.5, 2.), window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        img(self.source.clone())
                            .id("inspected-image")
                            .debug_selector(|| "inspector-image".into())
                            // GPUI otherwise installs the image's own aspect ratio on
                            // the scrollable child and can crop the initial preview.
                            .aspect_ratio(layout.image.width / layout.image.height)
                            .w(layout.image.width)
                            .h(layout.image.height)
                            .mx_auto()
                            .mt(((height - layout.image.height) * 0.5).max(px(0.)))
                            .with_fallback(|| {
                                h_flex()
                                    .size_full()
                                    .justify_center()
                                    .child(
                                        Label::new(ui::t("Image unavailable")).color(Color::Muted),
                                    )
                                    .into_any_element()
                            })
                            .object_fit(ObjectFit::Contain),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modal_layer::ModalLayer;
    use gpui::{DevicePixels, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};

    fn gallery(cx: &mut TestAppContext) -> &mut VisualTestContext {
        crate::tests::init_test(cx);
        let renderer = gpui::SvgRenderer::new(Arc::new(()));
        let svg = renderer
            .parse_svg(br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="2" height="1"/></svg>"#)
            .expect("image fixture");
        let image = |width, height| {
            renderer
                .render_parsed(
                    &svg,
                    gpui::SvgSize::ExactSize(size(DevicePixels(width), DevicePixels(height))),
                )
                .expect("rasterized fixture")
        };
        let small = image(60, 30);
        let large = image(1200, 600);
        let (layer, cx) = cx.add_window_view(|_, _| ModalLayer::new());
        cx.simulate_resize(size(px(500.), px(600.)));
        layer.update_in(cx, |layer, window, cx| {
            layer.toggle_modal(window, cx, |_, cx| {
                let mut viewer = ImageInspector::new(small.clone().into(), "Gallery".into(), cx);
                viewer.originals = vec![small, large];
                viewer.encode_png = Some(|_| anyhow::bail!("unexpected export"));
                viewer
            });
        });
        cx.run_until_parked();
        cx
    }

    fn image_width(cx: &mut VisualTestContext) -> Pixels {
        let scale = cx.update(|window, _| window.scale_factor());
        cx.debug_bounds("inspector-image")
            .expect("image")
            .size
            .width
            * scale
    }

    #[test]
    fn scale_label_compares_the_contained_image_to_the_original() {
        let viewport = size(px(640.), px(480.));
        let original = Some(size(px(80.), px(80.)));
        let fit = ImageLayout::new(viewport, original, Zoom::Fit(1.));
        assert_eq!(fit.image, size(px(480.), px(480.)));
        assert_eq!(fit.scale_label(), "600%");
        let native = ImageLayout::new(viewport, original, Zoom::Original(1.));
        assert_eq!(native.scale_label(), "100%");
        let reduced = ImageLayout::new(viewport, Some(size(px(1280.), px(640.))), Zoom::Fit(1.));
        assert_eq!(reduced.scale_label(), "50%");
        let document = ImageLayout::new(viewport, None, Zoom::Fit(1.5));
        assert_eq!(document.scale_label(), "1.50×");
    }

    #[gpui::test]
    fn zoom_steps_start_from_the_displayed_image(cx: &mut TestAppContext) {
        let cx = gallery(cx);
        for width in [60., 1200.] {
            let fitted = image_width(cx);
            assert_eq!(fitted, px(900.));
            cx.simulate_keystrokes("1");
            assert_eq!(image_width(cx), px(width));
            cx.simulate_scale_factor_change(1.);
            cx.run_until_parked();
            assert_eq!(image_width(cx), px(width));
            cx.simulate_scale_factor_change(2.);
            cx.run_until_parked();
            cx.simulate_keystrokes("=");
            assert_eq!(image_width(cx), px(width * 1.5));
            cx.simulate_keystrokes("-");
            assert_eq!(image_width(cx), px(width));
            cx.simulate_keystrokes("-");
            assert_eq!(image_width(cx), px(width / 1.5));
            cx.simulate_keystrokes("0");
            assert_eq!(image_width(cx), fitted);
            cx.simulate_keystrokes("right");
        }
        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("inspector-viewport").is_none());
    }

    #[gpui::test]
    fn tab_reaches_zoom_controls_and_close(cx: &mut TestAppContext) {
        let cx = gallery(cx);
        let fitted = image_width(cx);
        let press = |cx: &mut VisualTestContext, key: &'static str| {
            cx.simulate_keystrokes(key);
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse(key).expect("button activation key"),
            });
        };
        // The disabled Previous button must be skipped before Next, Copy, Save and 1:1.
        cx.simulate_keystrokes("tab tab tab tab");
        press(cx, "enter");
        assert_eq!(image_width(cx), px(60.));
        cx.simulate_keystrokes("tab");
        press(cx, "space");
        assert_eq!(image_width(cx), px(40.));
        cx.simulate_keystrokes("tab");
        press(cx, "enter");
        assert_eq!(image_width(cx), fitted);
        cx.simulate_keystrokes("tab");
        press(cx, "space");
        assert!(image_width(cx) > fitted);
        cx.simulate_keystrokes("tab tab shift-tab");
        press(cx, "enter");
        assert!(cx.debug_bounds("inspector-viewport").is_none());
    }
}
