use super::*;
use crate::controls::{icon, input};
use gpui::{Anchor, FontWeight};
use ui::{ContextMenu, PopoverMenu};

impl Browser {
    pub(super) fn inspector(&self, cx: &Context<Self>) -> impl IntoElement {
        let diagnostics = self.show_diagnostics;
        let refreshing = self.refreshing_diagnostics();
        // The default theme can use the same accent for a tinted surface and
        // its text. An outline keeps the selection independent of text color.
        let tab = |id: &'static str, label: &'static str, selected| {
            Button::new(id, label)
                .full_width()
                .label_size(LabelSize::Small)
                .style(ButtonStyle::OutlinedGhost)
                .toggle_state(selected)
                .selected_label_color(Color::Default)
                .selected_style(ButtonStyle::OutlinedCustom(
                    cx.theme().colors().border_focused,
                ))
        };
        let tabs = h_flex()
            .w_full()
            .gap_1()
            .child(div().flex_1().child(
                tab("inspector-notes", t("Annotations"), !diagnostics).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.show_diagnostics = false;
                        this.run(json!({"action":"annotations"}), Reply::Notes);
                        cx.notify();
                    },
                )),
            ))
            .child(
                div().flex_1().child(
                    tab("inspector-diagnostics", t("Diagnostics"), diagnostics)
                        .on_click(cx.listener(|this, _, _, cx| this.open_diagnostics(cx))),
                ),
            );
        let header = h_flex()
            .flex_none()
            .gap_1()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(div().flex_1().min_w_0().child(tabs))
            .child(if diagnostics {
                icon(
                    "refresh-diagnostics",
                    IconName::RotateCw,
                    t("Refresh Diagnostics"),
                )
                .disabled(refreshing)
                .on_click(cx.listener(|this, _, _, cx| this.open_diagnostics(cx)))
            } else {
                icon(
                    "pick-target",
                    IconName::Crosshair,
                    if self.picking {
                        t("Stop selecting")
                    } else {
                        t("Select an element or drag a region")
                    },
                )
                .toggle_state(self.picking)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx)))
            })
            .child(
                icon("close-inspector", IconName::Close, t("Close")).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.inspecting = false;
                        this.stop_picking();
                        window.focus(&this.focus, cx);
                        cx.notify();
                    },
                )),
            );

        let (id, title, disabled) = if diagnostics {
            (
                "debug-draft",
                t("Add diagnostics to Agent draft"),
                refreshing || self.diagnostics.is_none(),
            )
        } else {
            (
                "draft",
                t("Add to Agent draft"),
                self.notes.is_empty() && self.target.is_null(),
            )
        };
        let footer = div()
            .flex_none()
            .p_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Button::new(id, title)
                    .start_icon(Icon::new(IconName::LumaAgent).size(IconSize::Small))
                    .size(ButtonSize::Medium)
                    .style(ButtonStyle::Outlined)
                    .label_size(LabelSize::Small)
                    .full_width()
                    .truncate(true)
                    .tooltip(Tooltip::text(title))
                    .disabled(disabled)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.draft(diagnostics, window, cx)),
                    ),
            );
        v_flex()
            .flex_none()
            .when_else(
                self.layout == Layout::Wide,
                |panel| {
                    panel
                        .w(px(312.))
                        .max_w(relative(0.52))
                        .h_full()
                        .border_l_1()
                },
                |panel| {
                    panel
                        .w_full()
                        .h(relative(0.48))
                        .max_h(px(390.))
                        .border_t_1()
                },
            )
            .overflow_hidden()
            .border_color(cx.theme().colors().border_variant)
            .child(header)
            .when_else(
                diagnostics,
                |panel| panel.child(self.diagnostic_list(refreshing, cx)),
                |panel| panel.child(self.annotations(cx)),
            )
            .child(footer)
    }

    fn refreshing_diagnostics(&self) -> bool {
        self.pending
            .values()
            .any(|reply| matches!(reply, Reply::Diagnostics))
    }

    pub(super) fn open_diagnostics(&mut self, cx: &mut Context<Self>) {
        self.inspecting = true;
        self.show_diagnostics = true;
        self.stop_picking();
        if !self.refreshing_diagnostics() {
            self.run(json!({"action":"diagnostics"}), Reply::Diagnostics);
        }
        cx.notify();
    }

    pub(super) fn stop_picking(&mut self) {
        if self.picking {
            self.picking = false;
            self.anchor = None;
            self.highlight(None);
        }
    }

    fn annotations(&self, cx: &Context<Self>) -> impl IntoElement {
        let reference = self.target["ref"].as_str().unwrap_or_default();
        let content = v_flex()
            .w_full()
            .when(self.picking || self.target.is_null(), |content| {
                let title = t("Select an element or drag a region");
                content.child(
                    div().p_2().child(
                        Button::new("begin-pick", title)
                            .full_width()
                            .size(ButtonSize::Medium)
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::Crosshair).size(IconSize::Small))
                            .style(ButtonStyle::Outlined)
                            .toggle_state(self.picking)
                            .selected_label_color(Color::Default)
                            .selected_style(ButtonStyle::OutlinedCustom(
                                cx.theme().colors().border_focused,
                            ))
                            .tooltip(Tooltip::text(if self.picking {
                                t("Stop selecting")
                            } else {
                                title
                            }))
                            .truncate(true)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx))),
                    ),
                )
            })
            .when(!self.target.is_null(), |content| {
                content.child(self.annotation_editor(cx))
            })
            .when_else(
                self.notes.is_empty(),
                |content| content.child(empty_state(IconName::Notepad, t("No annotations yet"))),
                |content| {
                    content
                        .child(section_heading(
                            IconName::Notepad,
                            t("Annotations"),
                            self.notes.len(),
                            cx,
                        ))
                        .children(
                            self.notes
                                .iter()
                                .enumerate()
                                .map(|(index, note)| self.annotation(index, note, cx)),
                        )
                },
            );
        div()
            .id(SharedString::from(format!(
                "annotation-scroll-{reference}-{}",
                self.picking
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(content)
    }

    fn annotation_editor(&self, cx: &Context<Self>) -> Div {
        let target = &self.target;
        let selector = selector(target);
        let components = target["components"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(4)
            .collect::<Vec<_>>()
            .join(" ‹ ");
        let width = target["rect"]["width"].as_f64().unwrap_or_default();
        let height = target["rect"]["height"].as_f64().unwrap_or_default();
        let selected_text = target["selectedText"]
            .as_str()
            .filter(|text| !text.is_empty());
        let stale = self
            .notes
            .iter()
            .any(|note| note["ref"] == target["ref"] && note["stale"] == true);

        v_flex()
            .w_full()
            .gap_2()
            .p_2()
            .child(
                v_flex()
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("target-selector")
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .tooltip(Tooltip::text(selector.to_owned()))
                                    .child(
                                        Label::new(short_selector(selector))
                                            .truncate()
                                            .weight(FontWeight::MEDIUM)
                                            .color(Color::Accent),
                                    ),
                            )
                            .child(
                                Label::new(format!("{width:.0} × {height:.0}"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                icon(
                                    "element-shot",
                                    IconName::Image,
                                    t("Copy selection screenshot"),
                                )
                                .disabled(stale)
                                .on_click(cx.listener(
                                    |this, _, _, _| {
                                        this.send(json!({"op":"capture","ref":this.target["ref"]}))
                                    },
                                )),
                            ),
                    )
                    .when(!components.is_empty(), |card| {
                        card.child(
                            Label::new(components)
                                .truncate()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when_some(selected_text, |card, text| {
                        card.child(
                            Label::new(format!("“{text}”"))
                                .size(LabelSize::Small)
                                .line_clamp(2),
                        )
                    })
                    .when_some(target["source"]["file"].as_str(), |card, file| {
                        let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
                        let line = target["source"]["line"]
                            .as_u64()
                            .map(|line| format!(":{line}"))
                            .unwrap_or_default();
                        card.child(
                            Button::new("target-source", format!("{name}{line} ↗"))
                                .label_size(LabelSize::Small)
                                .color(Color::Accent)
                                .truncate(true)
                                .tooltip(Tooltip::text(file.to_owned()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.source(this.target["source"].clone(), window, cx)
                                })),
                        )
                    }),
            )
            .child(
                h_flex().gap_1p5().child(input(&self.comment, cx)).child(
                    Button::new("save-note", t("Save annotation"))
                        .label_size(LabelSize::Small)
                        .size(ButtonSize::Medium)
                        .style(ButtonStyle::Filled)
                        .disabled(stale || self.comment.read(cx).text(cx).trim().is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.annotate(cx))),
                ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new("toggle-styles", t("Live CSS"))
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(if self.show_styles {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall),
                            )
                            .aria_expanded(self.show_styles)
                            .disabled(stale || target["tag"] == "region")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_styles = !this.show_styles;
                                cx.notify();
                            })),
                    )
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
                            ),
                    ),
            )
            .when(
                self.show_styles && !stale && target["tag"] != "region",
                |editor| editor.child(self.style_editor(cx)),
            )
    }

    fn style_editor(&self, cx: &Context<Self>) -> Div {
        let browser = cx.weak_entity();
        let menu = PopoverMenu::new("style-properties")
            .anchor(Anchor::TopRight)
            .attach(Anchor::BottomRight)
            .trigger(icon(
                "choose-property",
                IconName::ChevronDown,
                t("CSS property"),
            ))
            .menu(move |window, cx| {
                let browser = browser.upgrade()?;
                let selected = browser.read(cx).property.read(cx).text(cx);
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    if let Some(styles) = browser.read(cx).target["styles"].as_object() {
                        for property in styles.keys() {
                            let browser = browser.clone();
                            let name = property.clone();
                            menu = menu.toggleable_entry(
                                name.clone(),
                                name == selected,
                                IconPosition::End,
                                None,
                                move |window, cx| {
                                    browser.update(cx, |browser, cx| {
                                        browser.set_property(&name, window, cx);
                                        window.focus(&browser.value.focus_handle(cx), cx);
                                    });
                                },
                            );
                        }
                    }
                    menu
                }))
            });
        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_1()
                    .child(input(&self.property, cx))
                    .child(menu),
            )
            .child(
                h_flex().gap_1().child(input(&self.value, cx)).child(
                    Button::new("apply-css", t("Apply"))
                        .style(ButtonStyle::Outlined)
                        .on_click(cx.listener(|this, _, _, cx| this.style(cx))),
                ),
            )
    }

    fn annotation(&self, index: usize, note: &Value, cx: &Context<Self>) -> Div {
        let id = note["id"].clone();
        let remove = id.clone();
        let number = note["id"].as_str().unwrap_or_default();
        let reference = note["ref"].clone();
        let deleted_reference = reference.clone();
        let resolved = note["status"] == "resolved";
        let stale = note["stale"] == true;
        let selected = reference == self.target["ref"];
        let secondary = if selected {
            Color::Default
        } else {
            Color::Muted
        };
        let selector = short_selector(selector(&note["target"]));
        let title = note["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or(&selector);
        let text = if stale {
            format!("{} {title}", t("Stale ·"))
        } else {
            title.to_owned()
        };
        let toggle = icon_for_note(index, resolved).on_click(cx.listener(move |this, _, _, _| {
            let status = if resolved { "open" } else { "resolved" };
            this.run(
                json!({"action":"resolve","id":id,"status":status}),
                Reply::Changed,
            );
        }));
        let edit = Button::new(("note", index), text.clone())
            .disabled(stale)
            .truncate(true)
            .color(if resolved { secondary } else { Color::Default })
            .tooltip(Tooltip::text(text))
            .on_click(cx.listener(move |this, _, _, _| {
                this.run(json!({"action":"inspect","ref":reference}), Reply::Pick);
            }));
        let delete = IconButton::new(("delete", index), IconName::Trash)
            .aria_label(t("Delete annotation"))
            .tooltip(Tooltip::text(t("Delete annotation")))
            .icon_color(secondary)
            .icon_size(IconSize::Small)
            .on_click(cx.listener(move |this, _, _, _| {
                this.run(
                    json!({"action":"delete","id":remove}),
                    Reply::Deleted(deleted_reference.clone()),
                )
            }));
        v_flex()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when(selected, |row| {
                row.relative()
                    .bg(cx.theme().colors().element_background)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(cx.theme().colors().border_focused),
                    )
            })
            .child(
                h_flex()
                    .gap_1()
                    .child(toggle)
                    .child(
                        Label::new(format!("#{number}"))
                            .color(secondary)
                            .size(LabelSize::Small),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().child(edit))
                    .child(delete),
            )
            .when(title != selector, |row| {
                row.child(
                    Label::new(selector.clone())
                        .ml_7()
                        .size(LabelSize::Small)
                        .color(secondary)
                        .truncate(),
                )
            })
            .children(
                note["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|change| {
                        let property = change["property"].as_str().unwrap_or_default();
                        let before = change["before"].as_str().unwrap_or_default();
                        let after = change["after"].as_str().unwrap_or_default();
                        Label::new(format!("{property}  {before} → {after}"))
                            .ml_7()
                            .size(LabelSize::Small)
                            .color(secondary)
                            .truncate_middle()
                    }),
            )
    }

    fn diagnostic_list(&self, refreshing: bool, cx: &Context<Self>) -> impl IntoElement {
        let mut content = v_flex().w_full();
        let mut empty = true;
        if let Some(data) = &self.diagnostics {
            for (category, icon, title) in [
                ("console", IconName::Terminal, t("Console")),
                ("network", IconName::ToolWeb, t("Network")),
            ] {
                let Some(items) = data[category].as_array().filter(|items| !items.is_empty())
                else {
                    continue;
                };
                empty = false;
                let mut entries = items.iter().rev().enumerate().collect::<Vec<_>>();
                entries.sort_by_key(|(_, item)| !is_error(item));
                content = content
                    .child(section_heading(icon, title, items.len(), cx))
                    .children(
                        entries
                            .into_iter()
                            .map(|(index, item)| self.diagnostic(category, index, item, cx)),
                    );
            }
        }
        div()
            .id("diagnostic-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(content.when(empty, |content| {
                content.child(empty_state(
                    IconName::ToolDiagnostics,
                    if refreshing {
                        t("Loading…")
                    } else {
                        t("No diagnostics recorded")
                    },
                ))
            }))
    }

    fn diagnostic(
        &self,
        category: &'static str,
        index: usize,
        item: &Value,
        cx: &Context<Self>,
    ) -> Div {
        let url = item["url"].as_str().unwrap_or_default();
        let level = item["level"]
            .as_str()
            .or_else(|| item["method"].as_str())
            .unwrap_or_default();
        let code = item["status"].as_u64().unwrap_or_default();
        let label = if code == 0 {
            level.to_owned()
        } else {
            format!("{level} {code}")
        };
        let color = if is_error(item) {
            Color::Error
        } else if matches!(level, "warning" | "warn") {
            Color::Warning
        } else {
            Color::Muted
        };
        let detail = item["message"].as_str().or_else(|| item["error"].as_str());
        let mut header = h_flex().gap_2().child(
            Label::new(label)
                .size(LabelSize::Small)
                .color(color)
                .weight(FontWeight::MEDIUM),
        );
        if let Some(line) = item["line"].as_u64()
            && let (Ok(source), Ok(current)) = (Url::parse(url), Url::parse(&self.url))
            && source.origin() == current.origin()
            && matches!(source.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            && source.path().contains('.')
        {
            let file = source.path().trim_start_matches('/').to_string();
            header = header.child(
                div().flex_1().min_w_0().overflow_hidden().child(
                    Button::new(("source", index), format!("{file}:{line} ↗"))
                        .label_size(LabelSize::Small)
                        .size(ButtonSize::Compact)
                        .color(Color::Accent)
                        .truncate(true)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.source(json!({"file":file,"line":line}), window, cx)
                        })),
                ),
            );
        } else if !url.is_empty() {
            header = header.child(
                div()
                    .id((category, index))
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .tooltip(Tooltip::text(url.to_owned()))
                    .child(
                        Label::new(url.to_owned())
                            .truncate_middle()
                            .size(LabelSize::Small),
                    ),
            );
        }
        v_flex()
            .px_3()
            .py_2()
            .gap_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(header)
            .when_some(detail, |row, detail| {
                row.child(Label::new(detail.to_owned()).size(LabelSize::Small))
            })
    }
}

fn selector(target: &Value) -> &str {
    target["selector"]
        .as_str()
        .filter(|selector| !selector.is_empty())
        .unwrap_or_else(|| {
            if target["tag"] == "region" {
                t("Region")
            } else {
                target["tag"].as_str().unwrap_or_default()
            }
        })
}

fn short_selector(selector: &str) -> String {
    selector.rsplit(" > ").next().unwrap_or(selector).to_owned()
}

fn is_error(item: &Value) -> bool {
    item["status"].as_u64().is_some_and(|status| status >= 400)
        || item["level"] == "error"
        || item["error"].is_string()
}

fn section_heading(icon: IconName, title: &'static str, count: usize, cx: &App) -> Div {
    h_flex()
        .px_3()
        .py_1p5()
        .gap_1p5()
        .bg(cx.theme().colors().editor_background)
        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
        .child(
            Label::new(title)
                .size(LabelSize::Small)
                .weight(FontWeight::MEDIUM),
        )
        .child(
            Label::new(count.to_string())
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
}

fn empty_state(icon: IconName, title: &'static str) -> Div {
    v_flex()
        .items_center()
        .py_8()
        .gap_2()
        .child(Icon::new(icon).color(Color::Muted))
        .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
}

fn icon_for_note(index: usize, resolved: bool) -> IconButton {
    let title = if resolved {
        t("Reopen annotation")
    } else {
        t("Resolve annotation")
    };
    IconButton::new(
        ("resolve", index),
        if resolved {
            IconName::Check
        } else {
            IconName::Circle
        },
    )
    .aria_label(title)
    .tooltip(Tooltip::text(title))
    .icon_color(if resolved {
        Color::Success
    } else {
        Color::Muted
    })
    .icon_size(IconSize::Small)
}
