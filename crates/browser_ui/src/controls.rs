use super::*;
use editor::actions::SelectAll;
use gpui::KeyDownEvent;

fn icon(id: &'static str, name: IconName, title: &'static str) -> IconButton {
    IconButton::new(id, name)
        .icon_size(IconSize::Small)
        .aria_label(title)
        .tooltip(Tooltip::text(title))
}

fn input(editor: &Entity<Editor>, cx: &App) -> Div {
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
    fn annotate(&mut self, cx: &mut Context<Self>) {
        self.run(json!({"action":"annotate","ref":self.target["ref"],"text":self.comment.read(cx).text(cx)}), Reply::Changed);
    }
    fn style(&mut self, cx: &mut Context<Self>) {
        self.run(
            json!({"action":"style","ref":self.target["ref"],"property":self.property.read(cx).text(cx).trim(),"value":self.value.read(cx).text(cx).trim()}),
            Reply::Changed,
        );
    }
    fn toggle_picker(&mut self, cx: &mut Context<Self>) {
        self.picking = !self.picking;
        self.anchor = None;
        if !self.picking {
            self.highlight(None);
        }
        self.inspecting = true;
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
                icon("mobile", IconName::Screen, t("Toggle mobile viewport"))
                    .toggle_state(self.mobile)
                    .on_click(cx.listener(|this, _, _, _| {
                        this.run(
                            if this.mobile {
                                json!({"action":"emulate"})
                            } else {
                                json!({"action":"emulate","mobile":true,"width":390,"height":844})
                            },
                            Reply::Mobile,
                        );
                    })),
            )
            .child(self.command("capture", IconName::Image, t("Copy page screenshot"), cx))
            .child(
                icon(
                    "diagnostics",
                    IconName::ToolDiagnostics,
                    t("Page diagnostics"),
                )
                .on_click(cx.listener(|this, _, _, _| {
                    this.inspecting = true;
                    this.run(json!({"action":"diagnostics"}), Reply::Diagnostics);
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
                    this.inspecting = !this.inspecting;
                    if this.inspecting {
                        this.run(json!({"action":"annotations"}), Reply::Notes);
                    } else {
                        this.picking = false;
                        this.highlight(None);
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
    fn inspector(&self, cx: &Context<Self>) -> impl IntoElement {
        let target = &self.target;
        let section = v_flex().gap_2().p_2().w_full();
        let mut content = section
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new(t("Annotations")).size(LabelSize::Small))
                    .child(
                        h_flex()
                            .child(
                                icon("undo", IconName::Undo, t("Undo style change")).on_click(
                                    cx.listener(|this, _, _, _| {
                                        this.run(json!({"action":"undo"}), Reply::Changed)
                                    }),
                                ),
                            )
                            .child(
                                icon("redo", IconName::RotateCw, t("Redo style change")).on_click(
                                    cx.listener(|this, _, _, _| {
                                        this.run(json!({"action":"redo"}), Reply::Changed)
                                    }),
                                ),
                            )
                            .child(
                                icon("close-inspector", IconName::Close, t("Close")).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.inspecting = false;
                                        this.picking = false;
                                        this.highlight(None);
                                        cx.notify();
                                    }),
                                ),
                            ),
                    ),
            )
            .when(self.picking, |panel| {
                panel.child(
                    Label::new(t("Select an element or drag a region"))
                        .size(LabelSize::Small)
                        .color(Color::Accent),
                )
            })
            .when(!self.picking && target.is_null(), |panel| {
                panel.child(
                    Button::new("pick-target", t("Select an element or drag a region"))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx))),
                )
            });
        if !target.is_null() {
            let selector = target["selector"]
                .as_str()
                .filter(|selector| !selector.is_empty())
                .unwrap_or(t("Region"));
            let components = target["components"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(4)
                .collect::<Vec<_>>()
                .join(" ‹ ");
            content = content
                .when(!components.is_empty(), |panel| {
                    panel.child(
                        Label::new(components)
                            .truncate()
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            div().flex_1().min_w_0().overflow_hidden().child(
                                Label::new(
                                    selector
                                        .rsplit(" > ")
                                        .next()
                                        .unwrap_or(selector)
                                        .to_string(),
                                )
                                .truncate()
                                .color(Color::Accent),
                            ),
                        )
                        .child(
                            icon(
                                "element-shot",
                                IconName::Image,
                                t("Copy selection screenshot"),
                            )
                            .on_click(cx.listener(|this, _, _, _| {
                                this.send(json!({"op":"capture","ref":this.target["ref"]}))
                            })),
                        ),
                )
                .child(
                    Label::new(format!(
                        "{} × {}",
                        target["rect"]["width"].as_f64().unwrap_or_default().round(),
                        target["rect"]["height"]
                            .as_f64()
                            .unwrap_or_default()
                            .round()
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .when_some(
                    target["selectedText"].as_str().filter(|s| !s.is_empty()),
                    |panel, text| panel.child(Label::new(text.to_string()).truncate()),
                )
                .when_some(target["source"]["file"].as_str(), |panel, file| {
                    panel.child(
                        Button::new(
                            "source",
                            format!(
                                "{}{} ↗",
                                file.rsplit(['/', '\\']).next().unwrap_or(file),
                                target["source"]["line"]
                                    .as_u64()
                                    .map(|line| format!(":{line}"))
                                    .unwrap_or_default()
                            ),
                        )
                        .truncate(true)
                        .tooltip(Tooltip::text(file.to_string()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.source(this.target["source"].clone(), window, cx)
                        })),
                    )
                })
                .child(
                    h_flex().gap_1().child(input(&self.comment, cx)).child(
                        icon("save-note", IconName::Check, t("Save annotation"))
                            .on_click(cx.listener(|this, _, _, cx| this.annotate(cx))),
                    ),
                );
            if target["tag"] != "region" {
                content = content
                    .child(
                        Label::new(t("Live CSS"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        h_flex().flex_wrap().gap_0p5().children(
                            [
                                "color",
                                "background-color",
                                "font-size",
                                "padding",
                                "margin",
                                "width",
                                "height",
                                "border-radius",
                                "display",
                                "gap",
                                "align-items",
                                "order",
                            ]
                            .into_iter()
                            .map(|name| {
                                Button::new(name, name)
                                    .size(ButtonSize::Compact)
                                    .label_size(LabelSize::Small)
                                    .toggle_state(self.property.read(cx).text(cx) == name)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_property(name, window, cx)
                                    }))
                            }),
                        ),
                    )
                    .child(h_flex().child(input(&self.property, cx)))
                    .child(
                        h_flex().gap_1().child(input(&self.value, cx)).child(
                            Button::new("apply-css", t("Apply"))
                                .on_click(cx.listener(|this, _, _, cx| this.style(cx))),
                        ),
                    );
            }
        }
        for (index, note) in self.notes.iter().enumerate() {
            let id = note["id"].clone();
            let remove = id.clone();
            let resolved = note["status"] == "resolved";
            let reference = note["ref"].clone();
            let stale = note["stale"] == true;
            let title = note["text"]
                .as_str()
                .filter(|text| !text.is_empty())
                .or_else(|| note["target"]["selector"].as_str())
                .unwrap_or_default();
            let number = note["id"].as_str().unwrap_or_default();
            let title = if stale {
                format!("{number}  {} {title}", t("Stale ·"))
            } else {
                format!("{number}  {title}")
            };
            let toggle =
                icon_for_note(index, resolved).on_click(cx.listener(move |this, _, _, _| {
                    let status = if resolved { "open" } else { "resolved" };
                    this.run(
                        json!({"action":"resolve","id":id,"status":status}),
                        Reply::Changed,
                    );
                }));
            let edit = Button::new(("note", index), title)
                .disabled(stale)
                .truncate(true)
                .on_click(cx.listener(move |this, _, _, _| {
                    this.run(json!({"action":"inspect","ref":reference}), Reply::Pick);
                }));
            let delete = IconButton::new(("delete", index), IconName::Trash)
                .aria_label(t("Delete annotation"))
                .icon_size(IconSize::Small)
                .on_click(cx.listener(move |this, _, _, _| {
                    this.run(json!({"action":"delete","id":remove}), Reply::Changed);
                }));
            content = content.child(
                h_flex()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .pt_1()
                    .child(toggle)
                    .child(div().flex_1().min_w_0().overflow_hidden().child(edit))
                    .child(delete),
            );
            for change in note["changes"].as_array().into_iter().flatten() {
                let text = format!(
                    "{}  {} → {}",
                    change["property"].as_str().unwrap_or_default(),
                    change["before"].as_str().unwrap_or_default(),
                    change["after"].as_str().unwrap_or_default()
                );
                content = content.child(
                    Label::new(text)
                        .truncate()
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
            }
        }
        if !self.notes.is_empty() || !self.target.is_null() {
            content = content.child(
                Button::new("draft", t("Add to Agent draft"))
                    .style(ButtonStyle::Filled)
                    .on_click(cx.listener(|this, _, window, cx| this.draft(false, window, cx))),
            );
        }
        if let Some(data) = &self.diagnostics {
            content = content.child(Label::new(t("Page diagnostics")).color(Color::Accent));
            for (index, item) in ["console", "network"]
                .into_iter()
                .flat_map(|key| data[key].as_array().into_iter().flatten())
                .take(24)
                .enumerate()
            {
                let url = item["url"].as_str().unwrap_or_default();
                let level = item["level"]
                    .as_str()
                    .or_else(|| item["method"].as_str())
                    .unwrap_or_default();
                let detail = item["message"]
                    .as_str()
                    .or_else(|| item["error"].as_str())
                    .unwrap_or(url);
                let code = item["status"].as_u64().unwrap_or_default();
                let label = if code == 0 {
                    level.to_string()
                } else {
                    format!("{level} {code}")
                };
                let color = if code >= 400 || level == "error" || item.get("error").is_some() {
                    Color::Error
                } else {
                    Color::Muted
                };
                content = content
                    .child(Label::new(label).size(LabelSize::Small).color(color))
                    .child(Label::new(detail.to_owned()).size(LabelSize::Small));
                if let Some(line) = item["line"].as_u64()
                    && let (Ok(source), Ok(current)) = (Url::parse(url), Url::parse(&self.url))
                    && source.origin() == current.origin()
                    && matches!(source.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                    && source.path().contains('.')
                {
                    let file = source.path().trim_start_matches('/').to_string();
                    content = content.child(
                        Button::new(("source", index), format!("{file}:{line} ↗"))
                            .truncate(true)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.source(json!({"file":file,"line":line}), window, cx)
                            })),
                    );
                }
            }
            content = content.child(
                Button::new("debug-draft", t("Add diagnostics to Agent draft"))
                    .on_click(cx.listener(|this, _, window, cx| this.draft(true, window, cx))),
            );
        }
        div()
            .id("inspect-scroll")
            .w(px(278.))
            .max_w(relative(0.48))
            .h_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(cx.theme().colors().border_variant)
            .child(content)
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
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
            "escape" if self.finding => self.find(window, cx),
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }
}

fn icon_for_note(index: usize, resolved: bool) -> IconButton {
    IconButton::new(
        ("resolve", index),
        if resolved {
            IconName::Check
        } else {
            IconName::Circle
        },
    )
    .aria_label(t("Toggle resolved"))
    .icon_size(IconSize::Small)
}

impl Render for Browser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.hidden {
            self.hidden = false;
            self.op("show");
        }
        v_flex()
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
            .when(!self.status.is_empty(), |view| {
                view.child(
                    h_flex()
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
            .when(!self.history.is_empty(), |view| {
                view.child(
                    v_flex()
                        .id("history-list")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .child(
                            Button::new("dismiss-history", t("Close")).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.history.clear();
                                    cx.notify();
                                },
                            )),
                        )
                        .children(
                            self.history
                                .iter()
                                .cloned()
                                .enumerate()
                                .map(|(index, url)| {
                                    Button::new(("entry", index), url.clone())
                                        .truncate(true)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.navigate(url.clone(), window, cx)
                                        }))
                                }),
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
    }
}
