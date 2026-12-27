use super::*;
use ui::ContextMenuEntry;

pub(super) fn control(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn reviewable(text: &str) -> bool {
    text.len() <= 4096
        && text
            .split(['\r', '\n', '\t'])
            .all(|part| valid_label(part, 4096))
}

impl ShellTab {
    pub(crate) fn title(&self) -> String {
        let environment = if self.instance.production {
            format!("{} · ", t("PROD"))
        } else {
            String::new()
        };
        let identity = if self.instance.name.is_empty() {
            self.instance.target()
        } else {
            format!("{} · {}", self.instance.title(), self.instance.target())
        };
        format!("{environment}{identity} · {}", self.number)
    }

    pub(super) fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connected || self.showing_previous {
            cx.stop_propagation();
            return;
        }
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|clipboard| clipboard.text())
        else {
            return;
        };
        if !text.contains(['\r', '\n']) && valid_label(&text, usize::MAX) {
            return;
        }
        cx.stop_propagation();
        if !reviewable(&text) {
            drop(window.prompt(
                PromptLevel::Warning,
                t("Paste blocked. Remove control characters or use a smaller selection."),
                Some(&self.title()),
                &[t("OK")],
                cx,
            ));
            return;
        }
        let preview = text.replace("\r\n", "\n").replace('\r', "\n");
        let message = format!(
            "{}\n{}\n\n{preview}",
            self.title(),
            t("Pasting may immediately run commands.")
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Paste multiple lines into this terminal?"),
            Some(&message),
            &[t("Cancel"), t("Paste")],
            cx,
        );
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(1) {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if this.generation == generation
                    && this.connected
                    && !this.showing_previous
                    && this.view.focus_handle(cx).contains_focused(window, cx)
                {
                    this.view
                        .read(cx)
                        .terminal()
                        .clone()
                        .update(cx, |terminal, _| terminal.paste(&text));
                }
            })
            .log_err();
        })
        .detach();
    }

    pub(super) fn search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.displayed();
        view.focus_handle(cx).focus(window, cx);
        if let Some(action) = cx.build_action("buffer_search::Deploy", None).log_err() {
            view.focus_handle(cx)
                .dispatch_action(action.as_ref(), window, cx);
        }
    }

    pub(super) fn refresh_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        // The workspace's search bar holds a handle to the displayed TerminalView.
        // Reconnecting or switching history replaces that view inside the same tab.
        let tab = cx.weak_entity();
        let panel = self.panel.clone();
        window.defer(cx, move |window, cx| {
            let (Some(tab), Some(panel)) = (tab.upgrade(), panel.upgrade()) else {
                return;
            };
            let Some(workspace) = panel.read(cx).workspace.upgrade() else {
                return;
            };
            let Some(pane) = workspace.read(cx).pane_for_item_id(tab.entity_id()) else {
                return;
            };
            let Some(item) = pane
                .read(cx)
                .active_item()
                .filter(|item| item.item_id() == tab.entity_id())
            else {
                return;
            };
            let toolbar = pane.read(cx).toolbar().clone();
            toolbar.update(cx, |toolbar, cx| {
                toolbar.set_active_item(Some(item.as_ref()), window, cx)
            });
        });
    }

    pub(super) fn share(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selection(cx)
            && let Some(panel) = self.panel.upgrade()
        {
            share_selection(
                panel.read(cx).workspace.clone(),
                crate::ops::SelectionSource::Terminal(self.instance.target()),
                text,
                window,
                cx,
            )
        }
    }

    pub(super) fn more(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let tab = cx.weak_entity();
        let generation = self.generation;
        PopoverMenu::new("ssh-more-actions")
            .trigger_with_tooltip(
                control("more-ssh", IconName::Ellipsis, t("More actions")),
                Tooltip::text(t("More actions")),
            )
            .menu(move |window, cx| {
                let current = tab.upgrade()?;
                let state = current.read(cx);
                if state.generation != generation {
                    return None;
                }
                let can_share = state.selection(cx).is_some();
                let has_previous = state.previous.is_some();
                let previous = state.showing_previous;
                let connected = state.connected;
                let title = state.title();
                let directory = state.path.clone();
                let panel = state.panel.upgrade()?;
                let snippets = panel.read(cx).registry.read(cx).catalog.snippets.clone();
                let multiple = panel
                    .read(cx)
                    .terminals
                    .iter()
                    .filter(|(_, tab)| tab.upgrade().is_some_and(|tab| tab.read(cx).live()))
                    .take(2)
                    .count()
                    == 2;
                let tab = tab.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let invoke = |label: &'static str,
                                  icon,
                                  action: fn(
                        &mut ShellTab,
                        &mut Window,
                        &mut Context<ShellTab>,
                    )| {
                        let tab = tab.clone();
                        ContextMenuEntry::new(label)
                            .icon(icon)
                            .handler(move |window, cx| {
                                if let Some(tab) = tab.upgrade() {
                                    tab.update(cx, |tab, cx| {
                                        if tab.generation == generation {
                                            action(tab, window, cx)
                                        }
                                    });
                                }
                            })
                    };
                    menu = menu
                        .header(title)
                        .item(invoke(
                            t("Search terminal"),
                            IconName::MagnifyingGlass,
                            |tab, window, cx| tab.search(window, cx),
                        ))
                        .item(
                            invoke(
                                t("Add selection to Agent"),
                                IconName::Sparkle,
                                |tab, window, cx| tab.share(window, cx),
                            )
                            .disabled(!can_share),
                        );
                    if has_previous {
                        menu = menu.item(invoke(
                            if previous {
                                t("Back to terminal")
                            } else {
                                t("Previous output")
                            },
                            IconName::HistoryRerun,
                            |tab, window, cx| tab.toggle_history(window, cx),
                        ));
                    }
                    if previous {
                        return menu;
                    }
                    if let Some(directory) = directory {
                        menu = menu.label(format!(
                            "SFTP {} · {}",
                            t("Starting directory"),
                            directory.display()
                        ));
                    }
                    if !connected {
                        return menu;
                    }
                    menu = menu
                        .separator()
                        .item(invoke(
                            t("New SSH terminal"),
                            IconName::Plus,
                            |tab, window, cx| tab.new_tab(false, window, cx),
                        ))
                        .item(invoke(
                            t("Split SSH terminal"),
                            IconName::Split,
                            |tab, window, cx| tab.new_tab(true, window, cx),
                        ))
                        .item(
                            invoke(t("Server overview"), IconName::SignalHigh, |tab, _, cx| {
                                tab.toggle_overview(cx)
                            })
                            .disabled(!cfg!(unix)),
                        )
                        .item(invoke(
                            t("Open files"),
                            IconName::FolderOpen,
                            |tab, window, cx| tab.open_files(window, cx),
                        ));
                    if multiple {
                        let owner = panel.clone();
                        menu = menu.item(
                            ContextMenuEntry::new(t("Insert into multiple terminals…"))
                                .icon(IconName::TerminalAlt)
                                .handler(move |window, cx| batch::show(owner.clone(), window, cx)),
                        );
                    }
                    let owner = panel.clone();
                    menu = menu.separator().item(
                        ContextMenuEntry::new(t("New snippet…"))
                            .icon(IconName::Notepad)
                            .handler(move |window, cx| {
                                SavePreset::show(owner.clone(), None, window, cx)
                            }),
                    );
                    if !snippets.is_empty() {
                        menu = menu.header(t("Insert without running"));
                    }
                    for (label, body) in snippets {
                        let item = tab.clone();
                        let remove = panel.clone();
                        menu = menu
                            .entry(label.clone(), None, move |window, cx| {
                                if let Some(item) = item.upgrade() {
                                    item.update(cx, |item, cx| {
                                        if item.generation == generation {
                                            item.insert(&body, window, cx)
                                        }
                                    })
                                }
                            })
                            .entry(
                                format!("{} · {}", t("Remove"), label),
                                None,
                                move |_, cx| {
                                    remove.update(cx, |panel, cx| {
                                        panel.change(
                                            |catalog| {
                                                catalog.snippets.remove(&label);
                                            },
                                            cx,
                                        );
                                    });
                                },
                            );
                    }
                    menu
                }))
            })
    }
}

impl Render for ShellTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let generation = self.generation;
        let history = self.showing_previous;
        let width = self
            .displayed()
            .read(cx)
            .terminal()
            .read(cx)
            .last_content
            .terminal_bounds
            .width();
        let narrow = width < px(480.);
        let active = self.focus_handle(cx).contains_focused(window, cx);
        let folder = self.path.as_deref().and_then(Path::to_str).unwrap_or("~");
        let target = self.instance.target();
        // The file browser has a configured starting directory. A plain SSH
        // shell can start elsewhere, and a prompt is not a trusted CWD report.
        let hint = format!(
            "{}\nSFTP {} · {}",
            self.title(),
            t("Starting directory"),
            folder
        );
        let mut toolbar = h_flex()
            .w_full()
            .h_8()
            .flex_none()
            .px_1p5()
            .gap_0p5()
            .overflow_hidden()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .when(self.instance.production, |row| {
                row.child(
                    Label::new(t("PROD"))
                        .size(LabelSize::XSmall)
                        .color(Color::Warning),
                )
            })
            .child(
                h_flex()
                    .id("ssh-identity")
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .tooltip(Tooltip::text(hint))
                    .child(
                        Icon::new(if history {
                            IconName::HistoryRerun
                        } else if self.connected {
                            IconName::Terminal
                        } else {
                            IconName::XCircle
                        })
                        .size(IconSize::Small)
                        .color(if !self.connected {
                            Color::Error
                        } else if active {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(Label::new(target).size(LabelSize::Small).truncate())
                    .when(!narrow && !history, |row| {
                        row.child(
                            Label::new(format!("SFTP · {folder}"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    }),
            );
        if history {
            toolbar = toolbar.child(
                Button::new("previous-output", t("Back to terminal"))
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_history(window, cx))),
            );
        } else if self.connected {
            toolbar = toolbar
                .child(
                    control("file-mode", IconName::FolderOpen, t("Open files")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            if this.generation == generation {
                                this.open_files(window, cx)
                            }
                        }),
                    ),
                )
                .child(
                    control("split-ssh", IconName::Split, t("Split SSH terminal")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            if this.generation == generation {
                                this.new_tab(true, window, cx)
                            }
                        }),
                    ),
                )
                .when(!narrow, |row| {
                    row.child(
                        control(
                            "terminal-search",
                            IconName::MagnifyingGlass,
                            t("Search terminal"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.search(window, cx))),
                    )
                    .when(cfg!(unix), |row| {
                        row.child(
                            control("monitor", IconName::SignalHigh, t("Server overview"))
                                .toggle_state(self.monitor.open)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_overview(cx))),
                        )
                    })
                    .child(
                        control("share-ssh", IconName::Sparkle, t("Add selection to Agent"))
                            .disabled(self.selection(cx).is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.share(window, cx))),
                    )
                })
                .child(
                    control("terminate-ssh", IconName::Power, t("Disconnect terminal")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            if this.generation == generation {
                                this.disconnect(cx)
                            }
                        }),
                    ),
                );
        } else if let Some(request) = self
            .panel
            .upgrade()
            .and_then(|panel| panel.read(cx).reconnect_request(generation))
        {
            toolbar = toolbar
                .child(
                    Label::new(t("Connecting…"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .child(
                    control("cancel-reconnect", IconName::Stop, t("Cancel connection")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.panel
                                .update(cx, |panel, cx| {
                                    panel.terminal_starts.remove(&request);
                                    cx.notify();
                                })
                                .log_err();
                            cx.notify();
                        }),
                    ),
                );
        } else {
            toolbar = toolbar
                .child(
                    Label::new(t("Disconnected"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    control("reconnect", IconName::RotateCw, t("Reconnect")).on_click(cx.listener(
                        move |this, _, window, cx| {
                            if this.generation == generation {
                                this.new_tab(false, window, cx)
                            }
                        },
                    )),
                );
        }
        v_flex()
            .size_full()
            .key_context("SshTerminal")
            .capture_action(
                cx.listener(|this, _: &terminal::Paste, window, cx| this.paste(window, cx)),
            )
            .capture_action(
                cx.listener(|this, _: &terminal::PasteText, window, cx| this.paste(window, cx)),
            )
            .capture_action(
                cx.listener(|this, _: &editor::actions::Paste, window, cx| this.paste(window, cx)),
            )
            .child(toolbar.child(self.more(cx)))
            .when(self.monitor.open && !history, |view| {
                view.child(self.overview(cx))
            })
            .child(
                div()
                    .min_h_0()
                    .flex_1()
                    .w_full()
                    .child(self.displayed().clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_previews_reject_controls_and_hidden_text() {
        assert!(reviewable("uname -a\r\ndf -Pk /\n"));
        assert!(reviewable("printf '\t中文'"));
        assert!(!reviewable("ls\n\x1b[2Jexit\n"));
        assert!(!reviewable("ls\u{202e}\n"));
        assert!(!reviewable(&"a".repeat(4097)));
    }
}
