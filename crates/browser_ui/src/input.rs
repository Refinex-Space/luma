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

fn fitted(pane: Bounds<Pixels>, device: Option<(u32, u32)>) -> Bounds<Pixels> {
    let Some((width, height)) = device else {
        return pane;
    };
    let ratio = ((f32::from(pane.size.width) - 20.) / width as f32)
        .min((f32::from(pane.size.height) - 20.) / height as f32)
        .clamp(0., 1.);
    let visible = size(px(width as f32 * ratio), px(height as f32 * ratio));
    Bounds::new(
        pane.origin
            + point(
                (pane.size.width - visible.width) * 0.5,
                (pane.size.height - visible.height) * 0.5,
            ),
        visible,
    )
}

fn local_point(bounds: Bounds<Pixels>, size: (u32, u32), position: Point<Pixels>) -> Point<Pixels> {
    let offset = position - bounds.origin;
    point(
        offset.x * (size.0 as f32 / f32::from(bounds.size.width).max(1.)),
        offset.y * (size.1 as f32 / f32::from(bounds.size.height).max(1.)),
    )
}

fn display_point(bounds: Bounds<Pixels>, size: (u32, u32), offset: Point<Pixels>) -> Point<Pixels> {
    point(
        offset.x * (f32::from(bounds.size.width) / size.0.max(1) as f32),
        offset.y * (f32::from(bounds.size.height) / size.1.max(1) as f32),
    )
}

fn pick_request(start: Point<Pixels>, end: Point<Pixels>, zoom: f32) -> Value {
    let width = f32::from(end.x - start.x).abs();
    let height = f32::from(end.y - start.y).abs();
    if width > 4. && height > 4. {
        json!({"action":"pick","x":f32::from(start.x.min(end.x))/zoom,
            "y":f32::from(start.y.min(end.y))/zoom,"width":width/zoom,"height":height/zoom})
    } else {
        json!({"action":"pick","x":f32::from(start.x)/zoom,"y":f32::from(start.y)/zoom})
    }
}

impl Browser {
    fn start_page(&self, cx: &Context<Self>) -> Div {
        let closed = self.engine.session.closed.borrow();
        let colors = cx.theme().colors();
        let page = v_flex()
            .absolute()
            .inset_0()
            .items_center()
            .bg(colors.editor_background)
            .px_4()
            .py_4();
        if closed.is_empty() {
            return page
                .justify_center()
                .gap_3()
                .child(
                    h_flex()
                        .size(px(48.))
                        .justify_center()
                        .rounded(px(14.))
                        .bg(colors.element_background)
                        .child(
                            Icon::new(IconName::ToolWeb)
                                .size(IconSize::Custom(rems_from_px(24_f32)))
                                .color(Color::Muted),
                        ),
                )
                .child(
                    div().max_w_full().text_center().child(
                        Label::new(t("Open a site or local development server"))
                            .weight(gpui::FontWeight::MEDIUM)
                            .line_clamp(2),
                    ),
                )
                .child(
                    Button::new("focus-url", t("Enter address"))
                        .key_binding(ui::KeyBinding::for_action_in(
                            &FocusAddress,
                            &self.address.focus_handle(cx),
                            cx,
                        ))
                        .size(ButtonSize::Medium)
                        .style(ButtonStyle::Outlined)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.focus_address(window, cx)),
                        ),
                );
        }
        let recent = v_flex()
            .w_full()
            .max_w(px(520.))
            .min_h_0()
            .gap_2()
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .child(
                        Icon::new(IconName::HistoryRerun)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(t("Recently closed tabs"))
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::MEDIUM),
                    ),
            )
            .child(
                v_flex()
                    .id("recent-browser-tabs")
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_1()
                    .children(closed.iter().rev().enumerate().map(|(index, url)| {
                        let reopen = url.clone();
                        let remove = url.clone();
                        let title = url.split(['?', '#']).next().unwrap_or(url).to_owned();
                        h_flex()
                            .flex_none()
                            .w_full()
                            .gap_1()
                            .p_1()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(colors.border_variant)
                            .child(
                                div().flex_1().min_w_0().overflow_hidden().child(
                                    Button::new(("recent-browser-url", index), title)
                                        .full_width()
                                        .truncate(true)
                                        .start_icon(
                                            Icon::new(IconName::ToolWeb)
                                                .size(IconSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if let Some(url) =
                                                this.engine.session.take_closed(Some(&reopen))
                                            {
                                                this.engine.session.notify_tabs(cx);
                                                this.navigate(url, window, cx);
                                            }
                                        })),
                                ),
                            )
                            .child(
                                IconButton::new(("forget-browser-url", index), IconName::Close)
                                    .aria_label(t("Remove from recently closed"))
                                    .tooltip(Tooltip::text(t("Remove from recently closed")))
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.engine.session.take_closed(Some(&remove)).is_some()
                                        {
                                            this.engine.session.notify_tabs(cx);
                                        }
                                    })),
                            )
                    })),
            );
        page.child(recent)
    }

    fn local(&self, position: Point<Pixels>) -> Point<Pixels> {
        local_point(self.bounds, self.device.unwrap_or(self.size), position)
    }
    fn displayed(&self, offset: Point<Pixels>) -> Point<Pixels> {
        self.offset + display_point(self.bounds, self.device.unwrap_or(self.size), offset)
    }
    pub(super) fn highlight(&mut self, at: Option<Point<Pixels>>) {
        self.hover_point = at;
        let Some(at) = at else {
            self.hover_rect = Value::Null;
            return;
        };
        // Keep just the latest pointer while a renderer hit test is in flight.
        if self
            .pending
            .values()
            .any(|reply| matches!(reply, Reply::Hover(_)))
        {
            return;
        }
        let zoom = self.zoom();
        self.run(
            json!({"action":"highlight","x":f32::from(at.x)/zoom,"y":f32::from(at.y)/zoom}),
            Reply::Hover(at),
        );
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
            .when_else(self.layout == Layout::Wide, |page| page.h_full(), |page| page.w_full())
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .cursor(cursor)
            .when(self.device.is_some(), |page| page.bg(cx.theme().colors().background))
            .on_hover(cx.listener(|this,hovered:&bool,_,cx| {
                if !hovered && this.picking {
                    this.highlight(None);
                    cx.notify();
                }
            }))
            .track_focus(&self.focus)
            .key_context("BrowserPage")
            .on_key_down(cx.listener(Self::press))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, _| {
                let key = &event.keystroke;
                this.send(json!({"op":"input","event":{"type":"keyUp","keyCode":key_name(&key.key),"modifiers":modifiers(key.modifiers)}}));
            }))
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                if this.is_blank() || !this.bounds.contains(&event.position) { return; }
                if this.picking {
                    this.hover_rect = Value::Null;
                    this.hover_point = Some(this.local(event.position));
                    cx.notify();
                }
                let local = this.local(event.position);
                let delta = event.delta.pixel_delta(px(32.));
                this.send(
                    json!({"op":"input","event":{"type":"mouseWheel","x":f32::from(local.x) as i32,"y":f32::from(local.y) as i32,
                    "deltaX":f32::from(delta.x),"deltaY":f32::from(delta.y),"canScroll":true,"modifiers":modifiers(event.modifiers)}}),
                );
                cx.stop_propagation();
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.is_blank() { return; }
                if !this.bounds.contains(&event.position) {
                    if this.hover_point.is_some() {
                        this.highlight(None);
                        cx.notify();
                    }
                    return;
                }
                if this.picking {
                    this.pointer = this.local(event.position);
                    if this.anchor.is_some() {
                        cx.notify();
                    } else if this.hover_point != Some(this.pointer) {
                        this.highlight(Some(this.pointer));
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
                        let bounds = entity.update(cx, |this, cx| {
                            let page = fitted(bounds, this.device);
                            if page != this.bounds || this.offset != page.origin - bounds.origin {
                                this.bounds = page;
                                this.offset = page.origin - bounds.origin;
                                this.highlight(None);
                                this.anchor = None;
                                cx.notify();
                            }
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
                            window.handle_input(&this.focus, ElementInputHandler::new(page, cx.entity()), cx);
                            page
                        });
                        if let Some(image) = frame {
                            if entity.read(cx).device.is_some() {
                                window.paint_quad(gpui::fill(bounds.dilate(px(1.)), cx.theme().colors().border));
                            }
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
                        if this.is_blank() {
                            window.focus(&this.address.focus_handle(cx), cx);
                            return;
                        }
                        if !this.bounds.contains(&event.position) {
                            return;
                        }
                        window.focus(&this.focus, cx);
                        this.op("focus");
                        this.context = None;
                        if this.picking {
                            if event.button != MouseButton::Left {
                                return;
                            }
                            this.highlight(None);
                            this.pointer = this.local(event.position);
                            this.anchor = Some(this.pointer);
                        } else {
                            this.mouse(
                                "mouseDown",
                                event.position,
                                event.button,
                                event.click_count,
                                event.modifiers,
                            );
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    button,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        if this.is_blank() {
                            return;
                        }
                        if let Some(start) = this.anchor.take() {
                            if this.bounds.contains(&event.position) {
                                let end = this.local(event.position);
                                this.run(pick_request(start, end, this.zoom()), Reply::Pick);
                            }
                            cx.notify();
                        } else if !this.picking && this.bounds.contains(&event.position) {
                            this.mouse(
                                "mouseUp",
                                event.position,
                                event.button,
                                event.click_count,
                                event.modifiers,
                            );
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
        let outline = if self.picking {
            &self.hover_rect
        } else {
            &self.target["rect"]
        };
        if self.inspecting && !self.show_diagnostics && self.anchor.is_none() && outline.is_object()
        {
            let value =
                |key: &str| px(outline[key].as_f64().unwrap_or_default() as f32 * self.zoom());
            let start = self.displayed(point(value("x"), value("y")));
            let end = self.displayed(point(
                value("x") + value("width"),
                value("y") + value("height"),
            ));
            let visible = Bounds::from_corners(start, end)
                .intersect(&Bounds::new(self.offset, self.bounds.size));
            if visible.size.width > px(0.) && visible.size.height > px(0.) {
                page = page.child(
                    div()
                        .absolute()
                        .left(visible.origin.x)
                        .top(visible.origin.y)
                        .w(visible.size.width)
                        .h(visible.size.height)
                        .border_1()
                        .border_color(cx.theme().colors().border_focused)
                        .bg(cx.theme().colors().text_accent.opacity(if self.picking {
                            0.14
                        } else {
                            0.06
                        })),
                );
            }
        }
        if self.inspecting && !self.show_diagnostics {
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
                let origin = self.displayed(point(
                    px(x as f32 * self.zoom()),
                    px(y as f32 * self.zoom()),
                ));
                if !self
                    .bounds
                    .contains(&(self.bounds.origin + origin - self.offset))
                {
                    continue;
                }
                page = page.child(
                    div()
                        .absolute()
                        .left((origin.x - px(22.)).max(self.offset.x))
                        .top((origin.y - px(22.)).max(self.offset.y))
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
            let start = self.displayed(start);
            let end = self.displayed(self.pointer);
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
        .when(self.is_blank(), |page| page.child(self.start_page(cx)))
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
            bounds.origin
                + display_point(self.bounds, self.device.unwrap_or(self.size), self.pointer),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitted_page_maps_zoomed_pointer_and_ignores_gutters() {
        let pane = Bounds::new(point(px(100.), px(50.)), size(px(800.), px(420.)));
        let device = (400, 800);
        let page = fitted(pane, Some(device));
        assert_eq!(page.size, size(px(200.), px(400.)));
        assert_eq!(page.origin, point(px(400.), px(60.)));
        assert!(!page.contains(&point(px(399.), px(80.))));
        let cursor = point(px(475.), px(185.));
        let local = local_point(page, device, cursor);
        assert_eq!(local, point(px(150.), px(250.)));
        assert_eq!(display_point(page, device, local), cursor - page.origin);
        let pick = pick_request(local, local, 1.25);
        assert_eq!(pick, json!({"action":"pick","x":120.,"y":200.}));
        assert_eq!(fitted(pane, None), pane);
    }

    #[test]
    fn picking_tolerates_pointer_jitter_and_normalizes_reverse_drags() {
        let start = point(px(110.), px(220.));
        let click = pick_request(start, point(px(109.), px(218.)), 1.);
        assert_eq!(click["x"], 110.);
        assert_eq!(click["y"], 220.);
        assert!(click.get("width").is_none());
        let region = pick_request(start, point(px(60.), px(120.)), 1.25);
        assert_eq!(
            region,
            json!({"action":"pick","x":48.,"y":96.,"width":40.,"height":80.})
        );
    }
}
