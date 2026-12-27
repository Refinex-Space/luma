use super::*;
use editor::actions::SelectAll;
use gpui::{Anchor, EntityInputHandler, KeyDownEvent, ScrollHandle};
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    Stacked,
    Inline,
    Wide,
}

impl Layout {
    fn for_width(width: Pixels, rem: Pixels) -> Self {
        if width < rem * 29. {
            Self::Stacked
        } else if width < rem * 42. {
            Self::Inline
        } else {
            Self::Wide
        }
    }
}

pub(super) struct PageHistory {
    entries: Vec<Value>,
    selected: usize,
    scroll: ScrollHandle,
}

impl PageHistory {
    pub(super) fn new(entries: Value) -> Self {
        let mut entries = match entries {
            Value::Array(entries) => entries,
            _ => Vec::new(),
        };
        entries.reverse();
        Self {
            entries,
            selected: 0,
            scroll: ScrollHandle::new(),
        }
    }

    fn results(&self, search: &str) -> impl Iterator<Item = &Value> {
        let search = search.trim().to_lowercase();
        self.entries.iter().filter(move |entry| {
            search.is_empty()
                || ["title", "url"].iter().any(|key| {
                    entry[*key]
                        .as_str()
                        .is_some_and(|text| text.to_lowercase().contains(&search))
                })
        })
    }

    pub(super) fn reset(&mut self) {
        self.selected = 0;
        self.scroll.scroll_to_item(0);
    }

    fn step(&mut self, search: &str, previous: bool) {
        let last = self.results(search).count().saturating_sub(1);
        self.selected = if previous {
            self.selected.saturating_sub(1)
        } else {
            self.selected.saturating_add(1)
        }
        .min(last);
        self.scroll.scroll_to_item(self.selected);
    }

    fn selected_entry(&self, search: &str) -> Option<&Value> {
        self.results(search).nth(self.selected)
    }
}

pub(super) fn icon(id: &'static str, name: IconName, title: &'static str) -> IconButton {
    IconButton::new(id, name)
        .icon_size(IconSize::Small)
        .aria_label(title)
        .tooltip(Tooltip::text(title))
}

fn toolbar_icon(id: &'static str, name: IconName, title: &'static str) -> IconButton {
    toolbar_button(id, name, title).tooltip(Tooltip::text(title))
}

fn toolbar_button(id: &'static str, name: IconName, title: &'static str) -> IconButton {
    IconButton::new(id, name)
        .aria_label(title)
        .icon_size(IconSize::Medium)
        .icon_color(Color::Muted)
        .hover_color(Color::Default)
        .size(ButtonSize::Medium)
        .width(px(28.))
        .tab_index(0isize)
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
        self.history = None;
        if !self.address.focus_handle(cx).is_focused(window) && !self.url.is_empty() {
            self.address.update(cx, |editor, cx| {
                editor.set_text(self.url.clone(), window, cx)
            });
        }
        window.focus(&self.address.focus_handle(cx), cx);
        self.address
            .update(cx, |editor, cx| editor.select_all(&SelectAll, window, cx));
        cx.notify();
    }
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        self.finding = !self.finding;
        if self.finding {
            window.focus(&self.find.focus_handle(cx), cx);
            self.find
                .update(cx, |editor, cx| editor.select_all(&SelectAll, window, cx));
        } else {
            self.matches.clear();
            self.send(json!({"op":"find","text":""}));
            window.focus(&self.focus_handle(cx), cx);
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
    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let colors = cx.theme().colors();
        let loading = self.state["loading"] == true;
        let empty = self.is_blank();
        let stacked = self.layout == Layout::Stacked && !empty;
        let address = self.address_bar(window, cx);
        let bar = v_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .px_1p5()
            .py_1p5()
            .bg(colors.panel_background)
            .border_b_1()
            .border_color(if loading {
                colors.border_focused
            } else {
                colors.border_variant
            });
        let row = h_flex().w_full().gap_1();
        if empty {
            bar.child(row.child(address).child(self.controls(cx)))
        } else if stacked {
            bar.child(
                row.justify_between()
                    .child(self.navigation(cx))
                    .child(self.page_tools(cx)),
            )
            .child(address)
        } else {
            bar.child(
                row.child(self.navigation(cx))
                    .child(address)
                    .child(self.page_tools(cx)),
            )
        }
    }

    fn navigation(&self, cx: &Context<Self>) -> Div {
        let command = |op: &'static str, name, title| {
            toolbar_icon(op, name, title).on_click(cx.listener(move |this, _, _, _| this.op(op)))
        };
        h_flex()
            .flex_none()
            .gap_0p5()
            .child(
                command("back", IconName::ArrowLeft, t("Back"))
                    .disabled(self.state["back"] != true)
                    .on_right_click(cx.listener(|this, _, _, _| this.op("history"))),
            )
            .child(
                command("forward", IconName::ArrowRight, t("Forward"))
                    .disabled(self.state["forward"] != true)
                    .on_right_click(cx.listener(|this, _, _, _| this.op("history"))),
            )
            .child(if self.state["loading"] == true {
                command("stop", IconName::Stop, t("Stop loading"))
            } else {
                toolbar_icon("reload", IconName::RotateCw, t("Reload"))
                    .tooltip(Tooltip::for_action_title_in(
                        t("Reload"),
                        &ReloadPage,
                        &self.focus,
                    ))
                    .on_click(cx.listener(|this, _, _, _| this.reload()))
            })
            .when(self.layout != Layout::Inline, |row| {
                row.child(command("history", IconName::Clock, t("Page history")))
            })
    }

    fn reload(&mut self) {
        self.capture_revision += 1;
        self.clear_shared_capture();
        self.send(json!({"op":"run","request":{"action":"reload"}}));
    }

    fn copy_url(&mut self, cx: &mut Context<Self>) {
        if !self.url.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.url.clone()));
            self.show_copied(t("Page URL copied"), cx);
        }
    }

    fn address_bar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let focused = self.address.focus_handle(cx).is_focused(window);
        let colors = cx.theme().colors();
        let editing = focused || self.url.is_empty();
        let leading_icon = if editing {
            IconName::MagnifyingGlass
        } else if self.url.starts_with("https://") {
            IconName::Lock
        } else {
            IconName::ToolWeb
        };
        let bar = h_flex()
            .debug_selector(|| "browser-address".into())
            .min_w_0()
            .when_else(
                self.layout == Layout::Stacked && !self.is_blank(),
                |bar| bar.w_full(),
                |bar| bar.flex_1(),
            )
            .h_8()
            .gap_1p5()
            .pl_2()
            .pr_1()
            .rounded(px(8.))
            .overflow_hidden()
            .border_1()
            .border_color(if focused {
                colors.border_focused
            } else {
                colors.border_variant
            })
            .bg(colors.editor_background)
            .child(
                Icon::new(leading_icon)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            );
        if editing {
            bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.address.clone()),
            )
            .child(
                icon("submit-url", IconName::ArrowRight, t("Go"))
                    .icon_color(Color::Accent)
                    .disabled(self.address.read(cx).is_empty(cx))
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            )
        } else {
            bar.child(
                div()
                    .id("page-address")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_text()
                    .tooltip(Tooltip::for_action_title_in(
                        self.url.clone(),
                        &FocusAddress,
                        &self.focus,
                    ))
                    .child(
                        Label::new(self.url.clone())
                            .truncate()
                            .size(LabelSize::Small),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.focus_address(window, cx))),
            )
            .child(
                icon("copy-url", IconName::Copy, t("Copy page URL"))
                    .icon_color(Color::Muted)
                    .on_click(cx.listener(|this, _, _, cx| this.copy_url(cx))),
            )
        }
    }

    fn page_tools(&self, cx: &Context<Self>) -> Div {
        h_flex()
            .flex_none()
            .gap_0p5()
            .child(
                toolbar_icon(
                    "inspect",
                    IconName::Crosshair,
                    if self.picking {
                        t("Stop selecting")
                    } else {
                        t("Select an element or drag a region")
                    },
                )
                .disabled(self.url.is_empty())
                .toggle_state(self.picking)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx))),
            )
            .when(self.layout == Layout::Wide, |row| {
                row.child(
                    toolbar_icon("capture", IconName::Image, t("Copy page screenshot"))
                        .disabled(self.url.is_empty())
                        .on_click(cx.listener(|this, _, _, _| this.op("capture"))),
                )
                .child(
                    toolbar_icon("mobile", IconName::Screen, t("Device toolbar"))
                        .toggle_state(self.device_bar)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_device_bar(cx))),
                )
            })
            .child(
                toolbar_icon("devtools", IconName::Debug, t("Toggle Chromium DevTools"))
                    .tooltip(Tooltip::for_action_title_in(
                        t("Toggle Chromium DevTools"),
                        &ToggleDevTools,
                        &self.focus,
                    ))
                    .on_click(cx.listener(|this, _, _, _| this.op("devtools"))),
            )
            .child(
                toolbar_icon(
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
                .disabled(!self.shared() && self.url.is_empty())
                .icon_color(if self.shared() {
                    Color::Warning
                } else {
                    Color::Muted
                })
                .on_click(cx.listener(|this, _, window, cx| this.confirm(false, window, cx))),
            )
            .child(self.controls(cx))
    }

    fn toggle_device_bar(&mut self, cx: &mut Context<Self>) {
        self.device_bar = !self.device_bar;
        self.change_viewport(self.device_bar.then_some((390, 844)), cx);
    }

    fn toggle_annotations(&mut self, cx: &mut Context<Self>) {
        self.inspecting = !self.inspecting || self.show_diagnostics;
        self.show_diagnostics = false;
        if self.inspecting {
            self.run(json!({"action":"annotations"}), Reply::Notes);
        } else {
            self.stop_picking();
        }
        cx.notify();
    }

    fn zoom_controls(&self, cx: &Context<Self>) -> Div {
        let zoom = self.zoom();
        h_flex()
            .w_full()
            .gap_1()
            .child(Label::new(t("Zoom")))
            .child(div().flex_1())
            .child(
                icon("zoom-out", IconName::Dash, t("Zoom out"))
                    .disabled(zoom <= 0.5)
                    .on_click(
                        cx.listener(|this, _, _, _| this.send(json!({"op":"zoom","step":-0.1}))),
                    ),
            )
            .child(
                Button::new("zoom-reset", format!("{:.0}%", zoom * 100.))
                    .width(px(54.))
                    .tooltip(Tooltip::text(t("Reset zoom")))
                    .on_click(cx.listener(|this, _, _, _| this.op("zoom"))),
            )
            .child(
                icon("zoom-in", IconName::Plus, t("Zoom in"))
                    .disabled(zoom >= 3.)
                    .on_click(
                        cx.listener(|this, _, _, _| this.send(json!({"op":"zoom","step":0.1}))),
                    ),
            )
    }

    fn controls(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let tab = cx.weak_entity();
        let label = t("Browser controls");
        PopoverMenu::new("browser-menu")
            .anchor(Anchor::TopRight)
            .attach(Anchor::BottomRight)
            .trigger_with_tooltip(
                toolbar_button("more", IconName::Ellipsis, label),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                let tab = tab.upgrade()?;
                Some(ContextMenu::build(window, cx, |menu, _, cx| {
                    let browser = tab.read(cx);
                    let menu = menu
                        .context(browser.focus_handle(cx))
                        .action_with_icon(
                            t("New browser tab"),
                            IconName::Plus,
                            Box::new(OpenBrowser),
                        )
                        .item(
                            ContextMenuEntry::for_action(
                                t("Reopen Closed Tab"),
                                Box::new(ReopenClosedTab),
                            )
                            .icon(IconName::HistoryRerun)
                            .disabled(browser.engine.session.closed.borrow().is_empty()),
                        );
                    let handler = |action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
                        let tab = tab.downgrade();
                        move |window: &mut Window, cx: &mut App| {
                            tab.update(cx, |this, cx| action(this, window, cx))
                                .log_err();
                        }
                    };
                    let devices = ContextMenuEntry::new(t("Device toolbar"))
                        .icon(IconName::Screen)
                        .toggle(IconPosition::End, browser.device_bar)
                        .handler(handler(|this, _, cx| this.toggle_device_bar(cx)));
                    let devtools = ContextMenuEntry::for_action(
                        t("Toggle Chromium DevTools"),
                        Box::new(ToggleDevTools),
                    )
                    .icon(IconName::Debug);
                    if browser.is_blank() {
                        return menu.when(!browser.engine.exited.get(), |menu| {
                            menu.separator().item(devices).item(devtools)
                        });
                    }
                    let zoom_tab = tab.downgrade();
                    menu.separator()
                        .item(
                            ContextMenuEntry::new(t("Page history"))
                                .icon(IconName::Clock)
                                .handler(handler(|this, _, _| this.op("history"))),
                        )
                        .action_with_icon(
                            t("Find in page"),
                            IconName::MagnifyingGlass,
                            Box::new(FindInPage),
                        )
                        .item(
                            ContextMenuEntry::new(t("Copy page URL"))
                                .icon(IconName::Copy)
                                .disabled(browser.url.is_empty())
                                .handler(handler(|this, _, cx| this.copy_url(cx))),
                        )
                        .item(
                            ContextMenuEntry::new(t("Open in external browser"))
                                .icon(IconName::ArrowUpRight)
                                .disabled(browser.url.is_empty())
                                .handler(handler(|this, _, cx| cx.open_url(&this.url))),
                        )
                        .separator()
                        .custom_row(move |_, cx| {
                            zoom_tab
                                .update(cx, |this, cx| this.zoom_controls(cx))
                                .unwrap_or_else(|_| div())
                                .into_any_element()
                        })
                        .item(devices)
                        .item(
                            ContextMenuEntry::new(t("Copy page screenshot"))
                                .icon(IconName::Image)
                                .disabled(browser.url.is_empty())
                                .handler(handler(|this, _, _| this.op("capture"))),
                        )
                        .item(
                            ContextMenuEntry::new(t("Add screenshot to Agent draft"))
                                .icon(IconName::LumaAgent)
                                .disabled(!browser.can_capture_for_draft())
                                .handler(handler(Self::capture_for_draft)),
                        )
                        .item(devtools)
                        .separator()
                        .item(
                            ContextMenuEntry::new(t("Page diagnostics"))
                                .icon(IconName::ToolDiagnostics)
                                .handler(handler(|this, _, cx| this.open_diagnostics(cx))),
                        )
                        .item(
                            ContextMenuEntry::new(format!(
                                "{} · {}",
                                t("Annotations"),
                                browser.notes.len()
                            ))
                            .icon(IconName::Notepad)
                            .toggle(
                                IconPosition::End,
                                browser.inspecting && !browser.show_diagnostics,
                            )
                            .handler(handler(|this, _, cx| this.toggle_annotations(cx))),
                        )
                        .item(
                            ContextMenuEntry::new(if browser.external {
                                t("Disconnect MCP")
                            } else {
                                t("Share via MCP")
                            })
                            .icon(IconName::Share)
                            .disabled(
                                browser.share.is_some()
                                    || browser.previewing
                                    || browser.url.is_empty(),
                            )
                            .handler(handler(|this, window, cx| this.confirm(true, window, cx))),
                        )
                }))
            })
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if matches!(key, "enter" | "escape" | "up" | "down")
            && let Some(editor) = [
                &self.address,
                &self.history_query,
                &self.find,
                &self.comment,
                &self.value,
            ]
            .into_iter()
            .find(|editor| editor.focus_handle(cx).is_focused(window))
            && editor.update(cx, |editor, cx| {
                editor.marked_text_range(window, cx).is_some()
            })
        {
            return;
        }
        match key {
            "escape" if self.history.is_some() => self.close_history(window, cx),
            "escape"
                if self
                    .shared_capture()
                    .is_some_and(|capture| capture.reviewing()) =>
            {
                self.clear_shared_capture();
                cx.notify();
            }
            "up" | "down" if self.history.is_some() => {
                if let Some(history) = &mut self.history {
                    history.step(&self.history_query.read(cx).text(cx), key == "up");
                    cx.notify();
                }
            }
            "enter" if self.history.is_some() => {
                if let Some(entry) = self.history.as_ref().and_then(|history| {
                    history.selected_entry(&self.history_query.read(cx).text(cx))
                }) {
                    self.visit(entry.clone(), window, cx);
                }
            }
            "escape" if self.address.focus_handle(cx).is_focused(window) => {
                self.address.update(cx, |editor, cx| {
                    editor.set_text(self.url.clone(), window, cx)
                });
                if !self.url.is_empty() {
                    window.focus(&self.focus, cx);
                    self.op("focus");
                }
                cx.notify();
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.hidden {
            self.hidden = false;
            self.op("show");
        }
        v_flex()
            .relative()
            .size_full()
            .overflow_hidden()
            .on_children_prepainted({
                let tab = cx.weak_entity();
                move |children, window, cx| {
                    // The toolbar spans the entire pane even when a side inspector
                    // or a simulated device narrows the Chromium surface.
                    let Some(toolbar) = children.first() else {
                        return;
                    };
                    let layout = Layout::for_width(toolbar.size.width, window.rem_size());
                    if let Some(tab) = tab.upgrade()
                        && tab.read(cx).layout != layout
                    {
                        tab.update(cx, |this, cx| {
                            this.layout = layout;
                            cx.notify();
                        });
                    }
                }
            })
            .key_context("Browser")
            .bg(cx.theme().colors().panel_background)
            .capture_key_down(cx.listener(Self::key))
            .on_action(
                cx.listener(|this, _: &FocusAddress, window, cx| this.focus_address(window, cx)),
            )
            .on_action(cx.listener(|this, _: &FindInPage, window, cx| this.find(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleDevTools, _, _| this.op("devtools")))
            .on_action(cx.listener(|this, _: &ReloadPage, _, _| this.reload()))
            .child(self.toolbar(window, cx))
            .when(self.device_bar, |view| view.child(self.devices(cx)))
            .when(self.finding, |view| {
                view.child(
                    h_flex()
                        .flex_none()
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
                        .flex_none()
                        .flex_wrap()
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
                        .when_some(self.shared_recipient(), |row, recipient| {
                            row.child(Label::new(recipient).size(LabelSize::Small).truncate())
                        })
                        .when(!self.activity.is_empty(), |row| {
                            row.child(
                                Label::new(self.activity.clone())
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                        })
                        .child(div().flex_1())
                        .when_some(self.shared_capture(), |row, capture| {
                            row.child(capture.button(cx))
                        })
                        .when(!self.endpoint.is_empty(), |row| {
                            row.child(
                                icon("copy-endpoint", IconName::Copy, t("Copy MCP endpoint"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            this.endpoint.clone(),
                                        ))
                                    })),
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
                        .flex_none()
                        .px_2()
                        .child(
                            div()
                                .id("popup-url")
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .tooltip(Tooltip::text(url.clone()))
                                .child(Label::new(url.clone()).truncate()),
                        )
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
            .map(|view| {
                if let Some(capture) = self.shared_capture().filter(|capture| capture.reviewing()) {
                    return view.child(capture.preview(&self.focus, cx));
                }
                view.child(
                    h_flex()
                        .flex_1()
                        .w_full()
                        .min_h_0()
                        .when(self.layout != Layout::Wide, |view| view.flex_col())
                        .child(self.viewport(cx))
                        .when(self.inspecting, |row| row.child(self.inspector(cx))),
                )
            })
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
                            div()
                                .id("browser-status")
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .tooltip(Tooltip::text(self.status.clone()))
                                .child(
                                    Label::new(self.status.clone())
                                        .line_clamp(3)
                                        .size(LabelSize::Small),
                                ),
                        )
                        .when(self.engine.exited.get(), |row| {
                            row.child(Button::new("retry", t("Retry")).on_click(
                                cx.listener(|this, _, window, cx| this.start(window, cx)),
                            ))
                        })
                        .when(!self.engine.exited.get(), |row| {
                            row.child(icon("dismiss", IconName::Close, t("Close")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.status.clear();
                                    cx.notify();
                                }),
                            ))
                        }),
                )
            })
            .when_some(self.copied.as_ref(), |view, (message, _)| {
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
                        .child(Label::new(*message).size(LabelSize::Small)),
                )
            })
            .when_some(self.history.as_ref(), |view, history| {
                view.child(self.history_dialog(history, cx))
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

    fn close_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }

    fn visit(&mut self, entry: Value, window: &mut Window, cx: &mut Context<Self>) {
        self.close_history(window, cx);
        if entry["current"] != true {
            self.revoke();
            self.send(json!({"op":"visit","index":entry["index"],"url":entry["url"]}));
        }
    }

    fn history_dialog(&self, history: &PageHistory, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let results = history
            .results(&self.history_query.read(cx).text(cx))
            .cloned()
            .collect::<Vec<_>>();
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
                .track_scroll(&history.scroll)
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
                        .when(index == history.selected, |row| {
                            row.bg(colors.element_selected)
                        })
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
    fn toolbar_and_inspector_follow_pane_width_and_ui_scale() {
        for width in [300., 360., 420.] {
            assert_eq!(Layout::for_width(px(width), px(16.)), Layout::Stacked);
        }
        assert_eq!(Layout::for_width(px(500.), px(16.)), Layout::Inline);
        assert_eq!(Layout::for_width(px(500.), px(20.)), Layout::Stacked);
        assert_eq!(Layout::for_width(px(720.), px(16.)), Layout::Wide);
    }

    #[test]
    fn keyboard_history_selection_tracks_filtered_entries() {
        let mut history = PageHistory::new(json!([
            {"index":1, "title":"Home", "url":"http://localhost/"},
            {"index":2, "title":"Settings", "url":"http://localhost/profile"},
            {"index":3, "title":"Help", "url":"http://localhost/docs", "current":true},
        ]));
        let selected_index = |history: &PageHistory, search| {
            history
                .selected_entry(search)
                .and_then(|entry| entry["index"].as_u64())
        };
        assert_eq!(selected_index(&history, ""), Some(3));
        history.step("", false);
        assert_eq!(selected_index(&history, ""), Some(2));
        history.reset();
        assert_eq!(selected_index(&history, " SETT "), Some(2));
        assert_eq!(selected_index(&history, "profile"), Some(2));
        history.step("profile", false);
        assert_eq!(selected_index(&history, "profile"), Some(2));
        history.step("no match", true);
        assert!(history.selected_entry("no match").is_none());
    }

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
