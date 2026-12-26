use crate::{ModalView, Workspace};
use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, ImageSource, ObjectFit,
    ScrollHandle, StyledImage as _, WeakEntity, img, point,
};
use std::sync::Arc;
use ui::prelude::*;
use util::ResultExt as _;

type EncodePng = fn(&gpui::RenderImage) -> anyhow::Result<gpui::Image>;

pub struct ImageInspector {
    source: ImageSource,
    title: SharedString,
    zoom: f32,
    originals: Vec<Arc<gpui::RenderImage>>,
    current: usize,
    original_size: bool,
    encode_png: Option<EncodePng>,
    export_error: Option<SharedString>,
    drag: Option<(gpui::Point<Pixels>, gpui::Point<Pixels>)>,
    scroll: ScrollHandle,
    focus: FocusHandle,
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
            self.drag = None;
            self.set_zoom(1., cx);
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
        self.original_size = !self.original_size;
        self.zoom = 1.;
        self.scroll.set_offset(Default::default());
        cx.notify();
    }

    fn new(source: ImageSource, title: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            source,
            title,
            zoom: 1.,
            originals: Vec::new(),
            current: 0,
            original_size: false,
            encode_png: None,
            export_error: None,
            drag: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn gallery_position(&self) -> (usize, usize, bool) {
        (self.current, self.originals.len(), self.original_size)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn scroll_offset(&self) -> gpui::Point<Pixels> {
        self.scroll.offset()
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.original_size = false;
        let old = self.zoom;
        self.zoom = zoom.clamp(1., 8.);
        let ratio = self.zoom / old;
        let size = self.scroll.bounds().size;
        let center = point(size.width * 0.5, size.height * 0.5);
        self.scroll
            .set_offset(center + (self.scroll.offset() - center) * ratio);
        if self.zoom == 1. {
            self.scroll.set_offset(Default::default());
        }
        cx.notify();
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
        // Escape can be bound to a workspace action before a raw key listener runs.
        let handle = window.window_handle();
        let escape = cx.listener(move |this, event: &gpui::KeystrokeEvent, window, cx| {
            if event.keystroke.key == "escape"
                && window.window_handle() == handle
                && this.focus.contains_focused(window, cx)
            {
                cx.stop_propagation();
                cx.emit(DismissEvent);
            }
        });
        window.use_keyed_state(("image-inspector-escape", cx.entity_id()), cx, |_, cx| {
            cx.intercept_keystrokes(escape)
        });
        let view = window.viewport_size();
        let width = (view.width * 0.90).min(px(1200.));
        let height = view.height * 0.68;
        let gallery = self.originals.len() > 1;
        let (image_width, image_height) = if self.original_size
            && let Some(image) = self.originals.get(self.current)
        {
            let size = image.size(0);
            (
                px(size.width.0 as f32 / window.scale_factor()),
                px(size.height.0 as f32 / window.scale_factor()),
            )
        } else {
            (width * self.zoom, height * self.zoom)
        };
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
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "+" | "=" => this.set_zoom(this.zoom + 0.5, cx),
                    "-" => this.set_zoom(this.zoom - 0.5, cx),
                    "0" => this.set_zoom(1., cx),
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
                                .toggle_state(self.original_size)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_original(cx))),
                        )
                    })
                    .child(
                        Button::new("reduce-image", "−")
                            .disabled(self.zoom <= 1.)
                            .aria_label(ui::t("Zoom out"))
                            .tooltip(ui::Tooltip::text(ui::t("Zoom out")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_zoom(this.zoom - 0.5, cx)),
                            ),
                    )
                    .child(
                        Button::new("fit-image", format!("{}%", (self.zoom * 100.) as u32))
                            .aria_label(ui::t("Fit to window"))
                            .tooltip(ui::Tooltip::text(ui::t("Fit to window")))
                            .on_click(cx.listener(|this, _, _, cx| this.set_zoom(1., cx))),
                    )
                    .child(
                        IconButton::new("enlarge-image", IconName::Plus)
                            .disabled(self.zoom >= 8.)
                            .aria_label(ui::t("Zoom in"))
                            .tooltip(ui::Tooltip::text(ui::t("Zoom in")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_zoom(this.zoom + 0.5, cx)),
                            ),
                    )
                    .child(
                        IconButton::new("close-image", IconName::Close)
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
                    .when(self.zoom > 1. || self.original_size, |pane| {
                        pane.cursor(if self.drag.is_some() {
                            gpui::CursorStyle::ClosedHand
                        } else {
                            gpui::CursorStyle::OpenHand
                        })
                    })
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                            if event.click_count == 2 {
                                this.set_zoom(if this.zoom == 1. { 2. } else { 1. }, cx);
                            } else if this.zoom > 1. || this.original_size {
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
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                        if event.modifiers.control || event.modifiers.platform {
                            let delta = event.delta.pixel_delta(px(16.)).y;
                            this.set_zoom(
                                this.zoom * (1. + f32::from(delta) * 0.01).clamp(0.5, 2.),
                                cx,
                            );
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        img(self.source.clone())
                            .id("inspected-image")
                            .debug_selector(|| "inspector-image".into())
                            // GPUI otherwise installs the image's own aspect ratio on
                            // the scrollable child and can crop the initial preview.
                            .aspect_ratio(image_width / image_height.max(px(1.)))
                            .w(image_width)
                            .h(image_height)
                            .when(self.original_size, |image| {
                                image
                                    .mx_auto()
                                    .mt(((height - image_height) * 0.5).max(px(0.)))
                            })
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
