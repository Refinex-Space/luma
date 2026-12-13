use super::*;
use editor::actions::SelectAll;
use gpui::KeyDownEvent;

pub(super) fn icon(id: &'static str, name: IconName, title: &'static str) -> IconButton {
    IconButton::new(id, name)
        .icon_size(IconSize::Small)
        .aria_label(title)
        .tooltip(Tooltip::text(title))
}

pub(super) fn input(editor: &Entity<Editor>, cx: &App) -> Div {
    h_flex()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .px_2()
        .h_7()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().editor_background)
        .child(editor.clone())
}

impl Browser {
    pub(super) fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.address.focus_handle(cx), cx);
        self.address
            .update(cx, |editor, cx| editor.select_all(&SelectAll, window, cx));
    }
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finding = !self.finding;
        if self.finding {
            window.focus(&self.find.focus_handle(cx), cx);
        } else {
            self.send(json!({"op":"find","text":""}));
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }
    fn search(&mut self, previous: bool, cx: &mut Context<Self>) {
        self.send(json!({"op":"find","text":self.find.read(cx).text(cx),"previous":previous}));
    }
    pub(super) fn annotate(&mut self, cx: &mut Context<Self>) {
        if self.comment.read(cx).text(cx).trim().is_empty() {
            return;
        }
        self.run(json!({"action":"annotate","ref":self.target["ref"],"text":self.comment.read(cx).text(cx)}), Reply::Changed);
    }
    pub(super) fn style(&mut self, cx: &mut Context<Self>) {
        self.run(
            json!({"action":"style","ref":self.target["ref"],"property":self.property.read(cx).text(cx).trim(),"value":self.value.read(cx).text(cx).trim()}),
            Reply::Changed,
        );
    }
    pub(super) fn toggle_picker(&mut self, cx: &mut Context<Self>) {
        self.picking = !self.picking;
        self.anchor = None;
        if !self.picking {
            self.highlight(None);
        }
        self.inspecting = true;
        self.show_diagnostics = false;
        self.run(json!({"action":"annotations"}), Reply::Notes);
        cx.notify();
    }
    fn command(
        &self,
        op: &'static str,
        name: IconName,
        title: &'static str,
        cx: &Context<Self>,
    ) -> IconButton {
        icon(op, name, title).on_click(cx.listener(move |this, _, _, _| this.op(op)))
    }
    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let loading = self.state["loading"] == true;
        h_flex()
            .w_full()
            .flex_none()
            .gap_0p5()
            .px_1p5()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                self.command("back", IconName::ArrowLeft, t("Back"), cx)
                    .disabled(self.state["back"] != true),
            )
            .child(
                self.command("forward", IconName::ArrowRight, t("Forward"), cx)
                    .disabled(self.state["forward"] != true),
            )
            .child(if loading {
                self.command("stop", IconName::Stop, t("Stop loading"), cx)
            } else {
                icon("reload", IconName::RotateCw, t("Reload")).on_click(cx.listener(
                    |this, _, _, _| this.send(json!({"op":"run","request":{"action":"reload"}})),
                ))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .mx_1()
                    .gap_1()
                    .h_7()
                    .rounded_md()
                    .px_2()
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        Icon::new(if self.url.starts_with("https://") {
                            IconName::Lock
                        } else {
                            IconName::ToolWeb
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(self.address.clone()),
            )
            .child(
                icon(
                    "inspect",
                    IconName::Crosshair,
                    t("Select an element or drag a region"),
                )
                .toggle_state(self.picking)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx))),
            )
            .child(self.command(
                "devtools",
                IconName::Debug,
                t("Toggle Chromium DevTools"),
                cx,
            ))
            .child(
                icon(
                    "sharing",
                    if self.shared() {
                        IconName::Stop
                    } else {
                        IconName::LumaAgent
                    },
                    if self.shared() {
                        t("Revoke browser access")
                    } else {
                        t("Share with the current Agent thread")
                    },
                )
                .icon_color(if self.shared() {
                    Color::Warning
                } else {
                    Color::Muted
                })
                .on_click(cx.listener(|this, _, window, cx| this.confirm(false, window, cx))),
            )
            .child(
                icon("more", IconName::Ellipsis, t("Browser controls"))
                    .toggle_state(self.more)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.more = !this.more;
                        cx.notify();
                    })),
            )
    }
    fn controls(&self, cx: &Context<Self>) -> Div {
        h_flex()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                icon("new-tab", IconName::Plus, t("New browser tab"))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenBrowser), cx)),
            )
            .child(self.command("history", IconName::Clock, t("Page history"), cx))
            .child(
                icon("find", IconName::MagnifyingGlass, t("Find in page"))
                    .on_click(cx.listener(|this, _, window, cx| this.find(window, cx))),
            )
            .child(
                icon("zoom-out", IconName::Dash, t("Zoom out")).on_click(
                    cx.listener(|this, _, _, _| this.send(json!({"op":"zoom","step":-0.1}))),
                ),
            )
            .child(
                Button::new("zoom-reset", format!("{:.0}%", self.zoom() * 100.))
                    .on_click(cx.listener(|this, _, _, _| this.op("zoom"))),
            )
            .child(
                icon("zoom-in", IconName::Plus, t("Zoom in")).on_click(
                    cx.listener(|this, _, _, _| this.send(json!({"op":"zoom","step":0.1}))),
                ),
            )
            .child(
                icon("mobile", IconName::Screen, t("Device toolbar"))
                    .toggle_state(self.device_bar)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.device_bar = !this.device_bar;
                        this.change_viewport(this.device_bar.then_some((390, 844)), cx);
                    })),
            )
            .child(self.command("capture", IconName::Image, t("Copy page screenshot"), cx))
            .child(
                icon(
                    "diagnostics",
                    IconName::ToolDiagnostics,
                    t("Page diagnostics"),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_diagnostics(cx);
                })),
            )
            .child(
                icon(
                    "external",
                    IconName::ArrowUpRight,
                    t("Open in external browser"),
                )
                .disabled(self.url.is_empty())
                .on_click(cx.listener(|this, _, _, cx| cx.open_url(&this.url))),
            )
            .child(
                Button::new(
                    "notes",
                    format!("{} · {}", t("Annotations"), self.notes.len()),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.inspecting = !this.inspecting || this.show_diagnostics;
                    this.show_diagnostics = false;
                    if this.inspecting {
                        this.run(json!({"action":"annotations"}), Reply::Notes);
                    } else {
                        this.stop_picking();
                    }
                    cx.notify();
                })),
            )
            .child(
                Button::new(
                    "mcp",
                    if self.external {
                        t("Disconnect MCP")
                    } else {
                        t("Share via MCP")
                    },
                )
                .disabled(self.share.is_some())
                .on_click(cx.listener(|this, _, window, cx| this.confirm(true, window, cx))),
            )
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" if self.history.is_some() => self.close_history(window, cx),
            "enter" if self.history.is_some() => {
                if let Some(entry) = self.history_results(cx).first() {
                    self.visit(entry.clone(), window, cx);
                }
            }
            "enter"
                if self
                    .device_width
                    .focus_handle(cx)
                    .contains_focused(window, cx)
                    || self
                        .device_height
                        .focus_handle(cx)
                        .contains_focused(window, cx) =>
            {
                self.apply_dimensions(cx)
            }
            "enter" => {
                if self.address.focus_handle(cx).contains_focused(window, cx) {
                    self.submit(window, cx);
                } else if self.find.focus_handle(cx).contains_focused(window, cx) {
                    self.search(event.keystroke.modifiers.shift, cx);
                } else if self.comment.focus_handle(cx).contains_focused(window, cx) {
                    self.annotate(cx);
                } else if self.value.focus_handle(cx).contains_focused(window, cx) {
                    self.style(cx);
                } else {
                    return;
                }
            }
            "escape" if self.picking => {
                self.stop_picking();
                cx.notify();
            }
            "escape" if self.finding => self.find(window, cx),
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }
}

impl Render for Browser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.hidden {
            self.hidden = false;
            self.op("show");
        }
        v_flex()
            .relative()
            .size_full()
            .overflow_hidden()
            .key_context("Browser")
            .bg(cx.theme().colors().panel_background)
            .capture_key_down(cx.listener(Self::key))
            .on_action(
                cx.listener(|this, _: &FocusAddress, window, cx| this.focus_address(window, cx)),
            )
            .on_action(cx.listener(|this, _: &FindInPage, window, cx| this.find(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleDevTools, _, _| this.op("devtools")))
            .on_action(cx.listener(|this, _: &ReloadPage, _, _| {
                this.send(json!({"op":"run","request":{"action":"reload"}}))
            }))
            .child(self.toolbar(cx))
            .when(self.more, |view| view.child(self.controls(cx)))
            .when(self.device_bar, |view| view.child(self.devices(cx)))
            .when(self.finding, |view| {
                view.child(
                    h_flex()
                        .gap_1()
                        .p_1()
                        .child(input(&self.find, cx))
                        .child(Label::new(self.matches.clone()))
                        .child(
                            icon("prev", IconName::ArrowUp, t("Previous match"))
                                .on_click(cx.listener(|this, _, _, cx| this.search(true, cx))),
                        )
                        .child(
                            icon("next", IconName::ArrowDown, t("Next match"))
                                .on_click(cx.listener(|this, _, _, cx| this.search(false, cx))),
                        )
                        .child(
                            icon("done", IconName::Close, t("Close"))
                                .on_click(cx.listener(|this, _, window, cx| this.find(window, cx))),
                        ),
                )
            })
            .when(self.shared(), |view| {
                view.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .child(
                            Label::new(if self.external {
                                t("MCP sharing")
                            } else {
                                t("Agent sharing")
                            })
                            .color(Color::Warning),
                        )
                        .child(Label::new(self.activity.clone()))
                        .when(!self.endpoint.is_empty(), |row| {
                            row.child(
                                Button::new("copy-endpoint", t("Copy MCP endpoint")).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            this.endpoint.clone(),
                                        ))
                                    }),
                                ),
                            )
                        })
                        .child(
                            Button::new("revoke", t("Revoke access")).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.revoke();
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .when_some(self.popup.clone(), |view, url| {
                view.child(
                    h_flex()
                        .px_2()
                        .child(Label::new(url.clone()).truncate())
                        .child(Button::new("allow-popup", t("Open in new tab")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.popup = None;
                                let owner = this.workspace.clone();
                                let session = this.engine.session.clone();
                                let url = url.clone();
                                window.defer(cx, move |window, cx| {
                                    if let Some(workspace) = owner.upgrade() {
                                        workspace.update(cx, |workspace, cx| {
                                            open(workspace, session, url, window, cx)
                                        });
                                    }
                                });
                            }),
                        ))
                        .child(icon("deny-popup", IconName::Close, t("Close")).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.popup = None;
                                cx.notify();
                            }),
                        )),
                )
            })
            .when_some(self.context.clone(), |view, link| {
                view.child(
                    h_flex()
                        .px_2()
                        .child(self.command("copy", IconName::Copy, t("Copy"), cx))
                        .child(
                            Button::new("paste", t("Paste"))
                                .on_click(cx.listener(|this, _, _, _| this.op("paste"))),
                        )
                        .when(!link.is_empty(), |row| {
                            row.child(Button::new("follow", t("Open link")).on_click(cx.listener(
                                move |this, _, window, cx| this.navigate(link.clone(), window, cx),
                            )))
                        })
                        .child(
                            icon("dismiss-context", IconName::Close, t("Close")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.context = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(self.viewport(cx))
                    .when(self.inspecting, |row| row.child(self.inspector(cx))),
            )
            .when(!self.status.is_empty(), |view| {
                view.child(
                    h_flex()
                        .absolute()
                        .bottom_2()
                        .left_2()
                        .max_w(relative(0.94))
                        .occlude()
                        .elevation_2(cx)
                        .py_1()
                        .px_2()
                        .gap_1()
                        .child(
                            div().flex_1().min_w_0().overflow_hidden().child(
                                Label::new(self.status.clone())
                                    .truncate()
                                    .size(LabelSize::Small),
                            ),
                        )
                        .when(self.engine.exited.get(), |row| {
                            row.child(Button::new("retry", t("Retry")).on_click(
                                cx.listener(|this, _, window, cx| this.start(window, cx)),
                            ))
                        })
                        .child(
                            icon("dismiss", IconName::Close, t("Close"))
                                .disabled(self.engine.exited.get())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.status.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(self.copied.is_some(), |view| {
                view.child(
                    h_flex()
                        .absolute()
                        .bottom_2()
                        .left_2()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .elevation_2(cx)
                        .child(
                            Icon::new(IconName::Check)
                                .color(Color::Success)
                                .size(IconSize::Small),
                        )
                        .child(Label::new(t("Screenshot copied")).size(LabelSize::Small)),
                )
            })
            .when(self.history.is_some(), |view| {
                view.child(self.history_dialog(cx))
            })
    }
}

const PRESETS: &[(&str, (u32, u32))] = &[
    ("iPhone SE", (375, 667)),
    ("iPhone 14", (390, 844)),
    ("iPhone 15 Pro Max", (430, 932)),
    ("Pixel 7", (412, 915)),
    ("Galaxy S20", (360, 800)),
    ("iPad Mini", (768, 1024)),
    ("iPad Air", (820, 1180)),
    ("Laptop", (1366, 768)),
    ("Desktop", (1920, 1080)),
];

fn dimensions(width: &str, height: &str, scale: f32) -> Option<(u32, u32)> {
    let width = width.trim().parse::<u32>().ok()?;
    let height = height.trim().parse::<u32>().ok()?;
    ((100..=4096).contains(&width)
        && (100..=4096).contains(&height)
        && (width * height) as f32 * scale * scale <= 16_777_216.)
        .then_some((width, height))
}

impl Browser {
    fn change_viewport(&mut self, device: Option<(u32, u32)>, cx: &mut Context<Self>) {
        let request = if let Some((width, height)) = device {
            json!({"action":"emulate","width":width,"height":height,"mobile":width.max(height)<1280})
        } else {
            json!({"action":"emulate"})
        };
        self.run(request, Reply::Viewport);
        cx.notify();
    }

    fn apply_dimensions(&mut self, cx: &mut Context<Self>) {
        if let Some(size) = dimensions(
            &self.device_width.read(cx).text(cx),
            &self.device_height.read(cx).text(cx),
            self.scale,
        ) {
            self.change_viewport(Some(size), cx);
        } else {
            self.status =
                t("Use 100–4096 px per side and at most 16 million physical pixels.").into();
            cx.notify();
        }
    }

    pub(super) fn sync_dimensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (width, height) = self.device.unwrap_or(self.size);
        self.device_width.update(cx, |editor, cx| {
            editor.set_text(width.to_string(), window, cx)
        });
        self.device_height.update(cx, |editor, cx| {
            editor.set_text(height.to_string(), window, cx)
        });
    }

    fn devices(&self, cx: &Context<Self>) -> impl IntoElement {
        let device = self.device;
        let name = match device {
            None => t("Window"),
            Some((width, height)) => PRESETS
                .iter()
                .find(|(_, size)| *size == (width, height) || *size == (height, width))
                .map(|(name, _)| t(name))
                .unwrap_or(t("Custom")),
        };
        let tab = cx.weak_entity();
        let menu = ui::PopoverMenu::new("devices")
            .trigger(
                Button::new("preset", name)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .anchor(gpui::Anchor::TopLeft)
            .menu(move |window, cx| {
                let tab = tab.clone();
                Some(ui::ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let change = |size| {
                        let tab = tab.clone();
                        move |_: &mut Window, cx: &mut App| {
                            tab.update(cx, |this, cx| this.change_viewport(size, cx))
                                .log_err();
                        }
                    };
                    menu = menu
                        .toggleable_entry(
                            t("Window"),
                            device.is_none(),
                            IconPosition::End,
                            None,
                            change(None),
                        )
                        .separator();
                    for &(label, (width, height)) in PRESETS {
                        if label == "iPad Mini" || label == "Laptop" {
                            menu = menu.separator();
                        }
                        menu = menu.toggleable_entry(
                            format!("{}    {width} × {height}", t(label)),
                            name == t(label),
                            IconPosition::End,
                            None,
                            change(Some((width, height))),
                        );
                    }
                    menu
                }))
            });
        let (width, height) = device.unwrap_or(self.size);
        h_flex()
            .w_full()
            .flex_none()
            .justify_center()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .bg(cx.theme().colors().surface_background)
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(menu)
            .when(device.is_some(), |bar| {
                bar.child(
                    h_flex()
                        .gap_1()
                        .child(div().w(px(62.)).child(input(&self.device_width, cx)))
                        .child(Label::new("×").color(Color::Muted))
                        .child(div().w(px(62.)).child(input(&self.device_height, cx)))
                        .child(
                            icon(
                                "apply-dimensions",
                                IconName::Check,
                                t("Apply viewport size"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.apply_dimensions(cx))),
                        )
                        .child(
                            icon("rotate", IconName::RotateCw, t("Rotate viewport")).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.change_viewport(Some((height, width)), cx)
                                }),
                            ),
                        )
                        .child(
                            Label::new(format!(
                                "{:.0}%",
                                f32::from(self.bounds.size.width) * 100. / width as f32
                            ))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                        ),
                )
            })
            .when(device.is_none(), |bar| {
                bar.child(
                    Button::new(
                        "custom-size",
                        format!("{width} × {height}  ·  {}", t("Custom")),
                    )
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.change_viewport(Some((width.max(100), height.max(100))), cx)
                    })),
                )
            })
            .child(
                icon("close-device", IconName::Close, t("Restore window size")).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.device_bar = false;
                        this.change_viewport(None, cx);
                    }),
                ),
            )
    }

    fn history_results(&self, cx: &App) -> Vec<Value> {
        let search = self.history_query.read(cx).text(cx).trim().to_lowercase();
        self.history
            .iter()
            .flatten()
            .filter(|entry| {
                ["title", "url"].iter().any(|key| {
                    entry[*key]
                        .as_str()
                        .is_some_and(|text| text.to_lowercase().contains(&search))
                })
            })
            .cloned()
            .collect()
    }

    fn close_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn visit(&mut self, entry: Value, window: &mut Window, cx: &mut Context<Self>) {
        self.close_history(window, cx);
        if entry["current"] != true {
            self.revoke();
            self.send(json!({"op":"visit","index":entry["index"],"url":entry["url"]}));
        }
    }

    fn history_dialog(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let results = self.history_results(cx);
        let empty = results.is_empty();
        let header = h_flex()
            .gap_2()
            .px_3()
            .py_2()
            .flex_none()
            .child(
                Icon::new(IconName::Clock)
                    .color(Color::Muted)
                    .size(IconSize::Small),
            )
            .child(Label::new(t("Page history")).weight(gpui::FontWeight::SEMIBOLD))
            .child(div().flex_1())
            .child(
                icon("dismiss-history", IconName::Close, t("Close"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_history(window, cx))),
            );
        let entries =
            v_flex()
                .id("history-list")
                .w_full()
                .min_h_0()
                .overflow_y_scroll()
                .p_1()
                .when(empty, |list| {
                    list.child(
                        div()
                            .p_3()
                            .child(Label::new(t("No matching pages")).color(Color::Muted)),
                    )
                })
                .children(results.into_iter().enumerate().map(|(index, entry)| {
                    let title = entry["title"].as_str().unwrap_or_default();
                    let url = entry["url"].as_str().unwrap_or_default();
                    let current = entry["current"] == true;
                    h_flex()
                        .id(("history-row", index))
                        .gap_2()
                        .flex_none()
                        .w_full()
                        .rounded_md()
                        .px_2()
                        .py_1p5()
                        .cursor_pointer()
                        .when(current, |row| row.bg(colors.element_selected.opacity(0.5)))
                        .hover(|style| style.bg(colors.element_hover))
                        .child(
                            Icon::new(IconName::ToolWeb)
                                .size(IconSize::Small)
                                .color(if current { Color::Accent } else { Color::Muted }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .when(!title.is_empty() && title != url, |col| {
                                    col.child(Label::new(title.to_owned()).truncate())
                                })
                                .child(
                                    Label::new(url.to_owned())
                                        .truncate()
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .when(current, |row| {
                            row.child(
                                Label::new(t("Current page"))
                                    .size(LabelSize::Small)
                                    .color(Color::Accent),
                            )
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.visit(entry.clone(), window, cx)
                        }))
                }));
        v_flex()
            .absolute()
            .inset_0()
            .occlude()
            .items_center()
            .pt_8()
            .bg(colors.text.opacity(0.09))
            .child(
                v_flex()
                    .id("history-modal")
                    .elevation_3(cx)
                    .occlude()
                    .w(px(478.))
                    .max_w(relative(0.94))
                    .max_h(relative(0.8))
                    .overflow_hidden()
                    .on_mouse_down_out(
                        cx.listener(|this, _, window, cx| this.close_history(window, cx)),
                    )
                    .child(header)
                    .child(
                        h_flex()
                            .flex_none()
                            .px_2()
                            .pb_2()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(input(&self.history_query, cx)),
                    )
                    .child(entries),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_dimensions_limit_the_physical_surface() {
        assert_eq!(dimensions(" 390 ", "844", 2.), Some((390, 844)));
        assert_eq!(dimensions("1920", "1080", 2.), Some((1920, 1080)));
        assert_eq!(dimensions("4096", "4096", 1.), Some((4096, 4096)));
        for (width, height) in [
            ("99", "844"),
            ("400", "4097"),
            ("4096", "4096"),
            ("abc", "844"),
        ] {
            assert_eq!(dimensions(width, height, 2.), None);
        }
    }
}
