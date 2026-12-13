use super::*;
use gpui::{
    CursorStyle, ElementInputHandler, EntityInputHandler, KeyDownEvent, Modifiers, MouseButton,
    UTF16Selection, canvas, point, size,
};
use std::ops::Range;

fn modifiers(flags: Modifiers) -> Vec<&'static str> {
    [
        (flags.control, "control"),
        (flags.platform, "meta"),
        (flags.shift, "shift"),
        (flags.alt, "alt"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect()
}
fn key_name(key: &str) -> &str {
    match key {
        "enter" => "Return",
        "escape" => "Escape",
        "space" => "Space",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "tab" => "Tab",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "home" => "Home",
        "end" => "End",
        other => other,
    }
}

impl Browser {
    fn local(&self, position: Point<Pixels>) -> Point<Pixels> {
        let offset = position - self.bounds.origin;
        point(
            offset.x * (self.size.0 as f32 / f32::from(self.bounds.size.width).max(1.)),
            offset.y * (self.size.1 as f32 / f32::from(self.bounds.size.height).max(1.)),
        )
    }
    pub(super) fn highlight(&mut self, at: Option<Point<Pixels>>) {
        let request = if let Some(at) = at {
            let zoom = self.zoom();
            json!({"action":"highlight","x":f32::from(at.x)/zoom,"y":f32::from(at.y)/zoom})
        } else {
            json!({"action":"highlight"})
        };
        self.send(json!({"op":"run","request":request}));
    }
    pub(super) fn zoom(&self) -> f32 {
        self.state["zoom"].as_f64().unwrap_or(1.) as f32
    }

    fn mouse(
        &mut self,
        event: &str,
        position: Point<Pixels>,
        button: MouseButton,
        count: usize,
        flags: Modifiers,
    ) {
        let local = self.local(position);
        self.pointer = local;
        let button = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            _ => "middle",
        };
        self.send(json!({"op":"input","event":{"type":event,"button":button,
            "x":f32::from(local.x).round() as i32,"y":f32::from(local.y).round() as i32,
            "clickCount":count,"modifiers":modifiers(flags)}}));
    }
    fn press(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let control = if cfg!(target_os = "macos") {
            key.modifiers.platform
        } else {
            key.modifiers.control
        };
        if control {
            match key.key.as_str() {
                "c" => self.op("copy"),
                "v" => self.op("paste"),
                "x" => self.op("cut"),
                "a" => self.op("selectAll"),
                "=" | "+" => self.send(json!({"op":"zoom","step":0.1})),
                "-" => self.send(json!({"op":"zoom","step":-0.1})),
                "0" => self.send(json!({"op":"zoom","step":0})),
                "[" => self.op("back"),
                "]" => self.op("forward"),
                _ => return,
            }
        } else if key.key == "escape" && self.picking {
            self.picking = false;
            self.anchor = None;
            self.highlight(None);
            cx.notify();
        } else {
            if self.marked.is_empty() {
                let name = key_name(&key.key);
                let flags = modifiers(key.modifiers);
                self.send(json!({"op":"input","event":{"type":"keyDown","keyCode":name,"modifiers":flags}}));
                if matches!(
                    name,
                    "Return"
                        | "Tab"
                        | "Backspace"
                        | "Escape"
                        | "Delete"
                        | "Left"
                        | "Right"
                        | "Up"
                        | "Down"
                        | "Home"
                        | "End"
                        | "PageUp"
                        | "PageDown"
                ) {
                    if name == "Return" {
                        self.send(json!({"op":"input","event":{"type":"char","keyCode":"\r"}}));
                    }
                    window.prevent_default();
                } else if !key.modifiers.control {
                    return;
                }
            } else {
                return;
            }
        }
        cx.stop_propagation();
    }

    pub(super) fn viewport(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let frame = self.frame.clone();
        let cursor = if self.picking {
            CursorStyle::Crosshair
        } else {
            match self.cursor.as_str() {
                "pointer" | "hand" => CursorStyle::PointingHand,
                "text" => CursorStyle::IBeam,
                _ => CursorStyle::Arrow,
            }
        };
        let mut page = div()
            .id("browser-page")
            .relative()
            .flex_1()
            .h_full()
            .min_w_0()
            .overflow_hidden()
            .cursor(cursor)
            .track_focus(&self.focus)
            .key_context("BrowserPage")
            .on_key_down(cx.listener(Self::press))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, _| {
                let key = &event.keystroke;
                this.send(json!({"op":"input","event":{"type":"keyUp","keyCode":key_name(&key.key),"modifiers":modifiers(key.modifiers)}}));
            }))
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                let local = this.local(event.position);
                let delta = event.delta.pixel_delta(px(32.));
                this.send(
                    json!({"op":"input","event":{"type":"mouseWheel","x":f32::from(local.x) as i32,"y":f32::from(local.y) as i32,
                    "deltaX":f32::from(delta.x),"deltaY":f32::from(delta.y),"canScroll":true,"modifiers":modifiers(event.modifiers)}}),
                );
                cx.stop_propagation();
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.picking {
                    this.pointer = this.local(event.position);
                    if this.anchor.is_some() {
                        cx.notify();
                    } else if this.last_hover.is_none_or(|last| last.elapsed() > Duration::from_millis(35)) {
                        this.highlight(Some(this.pointer));
                        this.last_hover = Some(Instant::now());
                    }
                } else {
                    let local = this.local(event.position);
                    let mut flags = modifiers(event.modifiers);
                    if event.pressed_button == Some(MouseButton::Left) {
                        flags.push("leftButtonDown");
                    }
                    this.send(json!({"op":"input","event":{"type":"mouseMove","x":f32::from(local.x) as i32,
                        "y":f32::from(local.y) as i32,"modifiers":flags}}));
                }
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        entity.update(cx, |this, cx| {
                            this.bounds = bounds;
                            let scale = this.scale;
                            if this.ack {
                                this.op("ack");
                                this.ack = false;
                            }
                            let width = (f32::from(bounds.size.width).round() as u32).clamp(1, 4096);
                            let height = (f32::from(bounds.size.height).round() as u32).clamp(1, 4096);
                            let height = height.min((16777216.0 / (width as f32 * scale * scale)) as u32);
                            if (width, height) != this.size {
                                this.size = (width, height);
                                this.send(json!({"op":"resize","width":width,"height":height}));
                            }
                            window.handle_input(&this.focus, ElementInputHandler::new(bounds, cx.entity()), cx);
                        });
                        if let Some(image) = frame {
                            window.paint_image(bounds, bounds, Default::default(), image, 0, false).log_err();
                        }
                    },
                )
                .size_full(),
            );
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            page = page
                .on_mouse_down(
                    button,
                    cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                        window.focus(&this.focus, cx);
                        this.op("focus");
                        this.context = None;
                        if this.picking {
                            this.pointer = this.local(event.position);
                            this.anchor = Some(this.pointer);
                        } else {
                            this.mouse("mouseDown", event.position, event.button, event.click_count, event.modifiers);
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    button,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        if let Some(start) = this.anchor.take() {
                            let end = this.local(event.position);
                            let zoom = this.zoom();
                            let width = f32::from(end.x - start.x).abs() / zoom;
                            let height = f32::from(end.y - start.y).abs() / zoom;
                            let mut request = json!({"action":"pick","x":f32::from(start.x.min(end.x))/zoom,"y":f32::from(start.y.min(end.y))/zoom});
                            if width > 4. && height > 4. {
                                request["width"] = width.into();
                                request["height"] = height.into();
                            }
                            this.run(request, Reply::Pick);
                            cx.notify();
                        } else if !this.picking {
                            this.mouse("mouseUp", event.position, event.button, event.click_count, event.modifiers);
                        }
                    }),
                )
                .on_mouse_up_out(
                    button,
                    cx.listener(|this, _, _, cx| {
                        if this.anchor.take().is_some() {
                            cx.notify();
                        }
                    }),
                );
        }
        if self.inspecting {
            for note in &self.notes {
                if note["stale"] == true || note["status"] == "resolved" {
                    continue;
                }
                let rect = &note["target"]["rect"];
                let (Some(x), Some(y), Some(id)) =
                    (rect["x"].as_f64(), rect["y"].as_f64(), note["id"].as_str())
                else {
                    continue;
                };
                let left =
                    self.bounds.size.width * (x as f32 * self.zoom() / self.size.0.max(1) as f32);
                let top =
                    self.bounds.size.height * (y as f32 * self.zoom() / self.size.1.max(1) as f32);
                page = page.child(
                    div()
                        .absolute()
                        .left(left - px(8.))
                        .top(top - px(8.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(19.))
                        .rounded_full()
                        .bg(cx.theme().colors().text_accent)
                        .text_color(cx.theme().colors().background)
                        .text_xs()
                        .child(id.to_string()),
                );
            }
        }
        page.when_some(self.anchor, |page, start| {
            let displayed = |offset: Point<Pixels>| {
                point(
                    offset.x * (f32::from(self.bounds.size.width) / self.size.0.max(1) as f32),
                    offset.y * (f32::from(self.bounds.size.height) / self.size.1.max(1) as f32),
                )
            };
            let start = displayed(start);
            let end = displayed(self.pointer);
            page.child(
                div()
                    .absolute()
                    .left(start.x.min(end.x))
                    .top(start.y.min(end.y))
                    .w((start.x - end.x).abs())
                    .h((start.y - end.y).abs())
                    .border_1()
                    .border_color(cx.theme().colors().border_focused)
                    .bg(cx.theme().colors().element_selected.opacity(0.35)),
            )
        })
        .when(self.url.is_empty() && self.frame.is_none(), |page| {
            page.child(
                v_flex()
                    .absolute()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::ToolWeb)
                            .size(IconSize::XLarge)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(t("Open a site or local development server"))
                            .color(Color::Muted),
                    )
                    .child(Button::new("focus-url", t("Enter address")).on_click(
                        cx.listener(|this, _, window, cx| this.focus_address(window, cx)),
                    )),
            )
        })
        .when(!self.marked.is_empty(), |page| {
            page.child(
                div()
                    .absolute()
                    .bottom_2()
                    .left_2()
                    .p_1()
                    .bg(cx.theme().colors().panel_background)
                    .child(Label::new(self.marked.clone())),
            )
        })
    }
}

impl EntityInputHandler for Browser {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        String::from_utf16(self.marked.encode_utf16().collect::<Vec<_>>().get(range)?).ok()
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked.clear();
        self.send(json!({"op":"text","text":text}));
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = text.into();
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds::new(
            bounds.origin + point(self.pointer.x, self.pointer.y),
            size(px(1.), px(18.)),
        ))
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
