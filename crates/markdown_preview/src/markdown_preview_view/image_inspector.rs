use super::*;
use gpui::{DismissEvent, ObjectFit, StyledImage as _, img};
use workspace::ModalView;

pub(super) struct ImageInspector {
    source: ImageSource,
    title: SharedString,
    pub(super) zoom: f32,
    drag: Option<(gpui::Point<Pixels>, gpui::Point<Pixels>)>,
    pub(super) scroll: ScrollHandle,
    focus: FocusHandle,
}

impl ImageInspector {
    pub(super) fn new(source: ImageSource, title: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            source,
            title,
            zoom: 1.,
            drag: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
        }
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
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
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(self.title.clone()).truncate()),
                    )
                    .child(
                        Button::new("reduce-image", "−")
                            .disabled(self.zoom <= 1.)
                            .tooltip(ui::Tooltip::text(ui::t("Zoom out")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_zoom(this.zoom - 0.5, cx)),
                            ),
                    )
                    .child(
                        Button::new("fit-image", format!("{}%", (self.zoom * 100.) as u32))
                            .tooltip(ui::Tooltip::text(ui::t("Fit to window")))
                            .on_click(cx.listener(|this, _, _, cx| this.set_zoom(1., cx))),
                    )
                    .child(
                        IconButton::new("enlarge-image", IconName::Plus)
                            .disabled(self.zoom >= 8.)
                            .tooltip(ui::Tooltip::text(ui::t("Zoom in")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_zoom(this.zoom + 0.5, cx)),
                            ),
                    )
                    .child(
                        IconButton::new("close-image", IconName::Close)
                            .tooltip(ui::Tooltip::text(ui::t("Close")))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .child(
                div()
                    .id("markdown-image-viewport")
                    .debug_selector(|| "inspector-viewport".into())
                    .w(width)
                    .h(height)
                    .overflow_scroll()
                    .track_scroll(&self.scroll)
                    .when(self.zoom > 1., |pane| {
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
                            } else if this.zoom > 1. {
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
                            .w(width * self.zoom)
                            .h(height * self.zoom)
                            .object_fit(ObjectFit::Contain),
                    ),
            )
    }
}
