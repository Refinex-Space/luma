use super::*;
use ui::HighlightedLabel;

impl ServerPanel {
    pub(super) fn host_row(
        &self,
        record: &directory::Record,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let host = &record.host;
        let id = host.id;
        let pending = self.pending.contains_key(&id) || self.terminal_pending(id);
        let selected = self.selected == Some(id);
        let grouped = self.interface.directory.query.is_empty() && self.filter() == Filter::All;
        let live = self.interface.directory.active.contains(&id);
        let disconnected = !live && self.interface.disconnected.contains(&id);
        let panel = cx.entity();
        let other = panel.clone();
        let running = self.automation.running_jobs(id) > 0;
        let manual = self.grants.keys().any(|(host, _)| *host == id);
        let diagnostics = self.diagnostics_enabled(id, cx);
        let tooltip = self.details(host, diagnostics, manual, cx);
        let (icon, color, status) = if pending {
            (IconName::LoadCircle, Color::Accent, t("Connecting…"))
        } else if disconnected {
            (IconName::XCircle, Color::Error, t("Disconnected"))
        } else if live {
            (IconName::Lock, Color::Success, t("Connected"))
        } else {
            (IconName::Server, Color::Muted, t("Saved"))
        };
        let title = if record.ambiguous {
            format!("{} · {}", host.title(), host.target())
        } else {
            host.title().to_owned()
        };
        let highlighted = directory::highlights(&title, &self.interface.directory.query);
        let focused = self.focus.contains_focused(window, cx);
        let version = host.session_id();
        let mut row = h_flex()
            .id(id)
            .group("ssh-profile")
            .h_7()
            .w_full()
            .min_w_0()
            .pr_1()
            .pl(if grouped { rems(2.5) } else { rems(0.5) })
            .gap_1()
            .rounded_sm()
            .when(selected, |row| {
                row.bg(if focused {
                    cx.theme().colors().element_selected
                } else {
                    cx.theme().colors().element_hover
                })
            })
            .when(!selected, |row| {
                row.hover(|style| style.bg(cx.theme().colors().element_hover))
            })
            .child(
                h_flex()
                    .id("profile")
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .gap_1p5()
                    .cursor_pointer()
                    .tooltip(Tooltip::text(format!("{status}\n{tooltip}")))
                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(
                        div().min_w_0().flex_1().child(
                            HighlightedLabel::new(title, highlighted)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
                    .when(host.favorite && !pending && !running, |row| {
                        row.child(
                            Icon::new(IconName::StarFilled)
                                .size(IconSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(host.production, |row| {
                        row.child(
                            Label::new(t("PROD"))
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(pending, |row| {
                        row.child(
                            Label::new(t("Connecting…"))
                                .size(LabelSize::XSmall)
                                .color(Color::Accent),
                        )
                    })
                    .when(disconnected && !pending, |row| {
                        row.child(
                            Label::new(t("Offline"))
                                .size(LabelSize::XSmall)
                                .color(Color::Error),
                        )
                    })
                    .when(self.automation.paused.contains(&id), |row| {
                        row.child(
                            Label::new(t("Paused"))
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(running, |row| {
                        row.child(
                            Label::new(t("Agent"))
                                .size(LabelSize::XSmall)
                                .color(Color::Accent),
                        )
                    })
                    .when(!running && !pending && (manual || diagnostics), |row| {
                        row.child(
                            Icon::new(if manual {
                                IconName::AgentActivity
                            } else {
                                IconName::AgentShield
                            })
                            .size(IconSize::Small)
                            .color(Color::Accent),
                        )
                    })
                    .when_some(self.tunnels.get(&id), |row, tunnel| {
                        row.child(Icon::new(IconName::Link).size(IconSize::Small).color(
                            if tunnel.ready {
                                Color::Success
                            } else {
                                Color::Muted
                            },
                        ))
                    })
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if !event.standard_click() || event.click_count() != 1 {
                                return;
                            }
                            let modifiers = event.modifiers();
                            let operation = if modifiers.alt {
                                Operation::Split
                            } else if modifiers.secondary(cx) {
                                Operation::Files
                            } else if modifiers.shift {
                                Operation::Terminal
                            } else {
                                Operation::Open
                            };
                            this.guarded_action(id, &version, operation, window, cx)
                        }),
                    ),
            );
        if pending {
            row = row.child(
                tool("stop-login", IconName::Stop, t("Cancel connection")).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.pending.remove(&id);
                        this.cancel_terminal_start(id, cx);
                        this.status = None;
                        cx.notify();
                    },
                )),
            );
        } else {
            row = row.child(
                h_flex()
                    .when(!selected, |actions| actions.visible_on_hover("ssh-profile"))
                    .child(
                        tool("ssh-files", IconName::FolderOpen, t("Open files")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.action(id, Operation::Files, window, cx)
                            }),
                        ),
                    ),
            );
        }
        let version = host.session_id();
        let context_version = version.clone();
        let menu = PopoverMenu::new("ssh-host-menu")
            .when(selected, |menu| {
                menu.with_handle(self.interface.selected_menu.clone())
            })
            .trigger_with_tooltip(
                IconButton::new("ssh-more", IconName::Ellipsis)
                    .icon_size(IconSize::Small)
                    .aria_label(t("Server actions"))
                    .when(!selected && !pending, |button| {
                        button.visible_on_hover("ssh-profile")
                    }),
                Tooltip::text(t("Server actions")),
            )
            .menu(move |window, cx| Self::profile_menu(panel.clone(), id, &version, window, cx));
        right_click_menu(id)
            .trigger(move |_, _, _| row.child(menu))
            .maybe_menu(move |window, cx| {
                Self::profile_menu(other.clone(), id, &context_version, window, cx)
            })
            .into_any_element()
    }

    fn profile_menu(
        panel: Entity<Self>,
        id: Uuid,
        version: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        if !panel.read(cx).target_visible(id, version, cx) {
            return None;
        }
        panel.update(cx, |panel, cx| {
            panel.selected = Some(id);
            cx.notify();
        });
        Self::host_menu(panel, id, window, cx)
    }

    fn details(&self, host: &Host, diagnostics: bool, manual: bool, cx: &App) -> String {
        let mut details = vec![
            format!("{} · {}", host.title(), host.target()),
            groups::label(&host.group),
            format!(
                "{} · {}",
                t("Route"),
                if host.auth == Auth::Alias {
                    t("SSH config")
                } else if host.via.is_empty() {
                    t("Direct")
                } else {
                    &host.via
                }
            ),
            self.disconnect_summary(host.id, cx),
        ];
        if !host.tags.is_empty() {
            details.push(host.tags.clone());
        }
        if host.production {
            details.push(t("Production").into());
        }
        if diagnostics {
            details.push(t("Project diagnostics enabled").into());
        }
        if manual {
            details.push(t("Shared with Agent").into());
        }
        if let Some(tunnel) = self.tunnels.get(&host.id) {
            details.push(format!(
                "{} · {}",
                tunnel.label,
                if tunnel.ready {
                    t("Active")
                } else {
                    t("Connecting…")
                }
            ));
        }
        details.join("\n")
    }
}

impl Render for ServerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_directory(cx);
        let registry = self.registry.read(cx);
        let enabled = registry.loaded && !registry.saving;
        let empty = self.interface.directory.empty();
        let filter = self.filter();
        let count = self.interface.directory.rows.len();
        let searching = !self.interface.directory.query.is_empty();
        let status = registry
            .error
            .clone()
            .map(|error| (error, Color::Error))
            .or_else(|| self.status.clone());
        let mut body = v_flex().min_h_0().w_full().px_1().flex_1();
        if empty && registry.loaded {
            body = body
                .px_3()
                .pt_4()
                .gap_2()
                .child(Label::new(t("Connect to a server")).weight(gpui::FontWeight::MEDIUM))
                .child(
                    Label::new(t("Open a terminal or transfer files over SFTP."))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("add-server", t("New server"))
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .disabled(!enabled)
                        .on_click(cx.listener(|_, _, window, cx| {
                            connection::show(cx.entity(), None, false, window, cx)
                        })),
                )
                .child(
                    div().debug_selector(|| "new-group-button".into()).child(
                        Button::new("empty-create-group", t("New group"))
                            .full_width()
                            .start_icon(Icon::new(IconName::FolderAdd).size(IconSize::Small))
                            .disabled(!enabled)
                            .on_click(cx.listener(|_, _, window, cx| {
                                groups::show(cx.entity(), None, window, cx)
                            })),
                    ),
                );
        } else if !registry.loaded || count == 0 {
            let message = if !registry.loaded {
                t("Loading…")
            } else if searching {
                t("No matching servers")
            } else if filter == Filter::Active {
                t("No active connections")
            } else if filter == Filter::Favorites {
                t("No favorites")
            } else {
                t("No recent servers")
            };
            body = body.p_2().when(registry.error.is_none(), |body| {
                body.child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            });
        } else {
            body = body.child(
                uniform_list(
                    "servers-list",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        range
                            .filter_map(|index| this.directory_row(index, window, cx))
                            .collect()
                    }),
                )
                .track_scroll(self.scroll_handle())
                .size_full(),
            );
        }
        v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("Servers")
            .on_action(cx.listener(|this, _: &FindServer, window, cx| {
                this.search.focus_handle(cx).focus(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &menu::SelectNext, _, cx| this.navigate(false, false, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.navigate(true, false, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectFirst, _, cx| this.navigate(false, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectLast, _, cx| this.navigate(true, true, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.confirm_visible(Operation::Open, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.confirm_visible(Operation::Files, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenFiles, window, cx| {
                this.confirm_visible(Operation::Files, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenTerminal, window, cx| {
                this.confirm_visible(Operation::Terminal, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitTerminal, window, cx| {
                this.confirm_visible(Operation::Split, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ServerActions, window, cx| this.selected_menu(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::Restart, window, cx| this.selected_menu(window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if !this.search.read(cx).text(cx).is_empty() {
                    this.search
                        .update(cx, |editor, cx| editor.clear(window, cx));
                    cx.notify();
                } else if this.search.focus_handle(cx).is_focused(window) {
                    this.focus.focus(window, cx);
                } else {
                    this.workspace
                        .update(cx, |workspace, cx| workspace.focus_center_pane(window, cx))
                        .log_err();
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .h_9()
                    .px_2()
                    .gap_0p5()
                    .child(
                        Label::new(t("Servers"))
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .size(LabelSize::Small),
                    )
                    .child(div().flex_1())
                    .child(
                        tool("ssh-quick", IconName::BoltOutlined, t("Quick connect"))
                            .tooltip(Tooltip::for_action_title(t("Quick connect"), &QuickConnect))
                            .on_click(cx.listener(|_, _, window, cx| {
                                connection::show(cx.entity(), None, true, window, cx)
                            })),
                    )
                    .child(
                        div().debug_selector(|| "new-server-button".into()).child(
                            tool("ssh-new", IconName::Plus, t("New server"))
                                .tooltip(Tooltip::for_action_title(t("New server"), &NewServer))
                                .disabled(!enabled)
                                .on_click(cx.listener(|_, _, window, cx| {
                                    connection::show(cx.entity(), None, false, window, cx)
                                })),
                        ),
                    )
                    .child(self.layouts(cx)),
            )
            .when(!empty, |view| {
                let mut filters = h_flex().px_2().pb_1().gap_0p5().flex_none();
                for (mode, id, label, icon) in [
                    (Filter::All, "all-servers", t("All"), IconName::ListTree),
                    (
                        Filter::Favorites,
                        "favorite-servers",
                        t("Favorites"),
                        IconName::Star,
                    ),
                    (
                        Filter::Recent,
                        "recent-servers",
                        t("Recent"),
                        IconName::HistoryRerun,
                    ),
                    (
                        Filter::Active,
                        "active-servers",
                        t("Active"),
                        IconName::SignalHigh,
                    ),
                ] {
                    let text = if mode == Filter::Active {
                        format!("{} {}", label, self.interface.directory.active.len())
                    } else {
                        label.to_owned()
                    };
                    filters = filters.child(
                        tool(id, icon, label)
                            .tooltip(Tooltip::text(text))
                            .toggle_state(mode == filter)
                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.recent = mode == Filter::Recent;
                                this.connected_only = mode == Filter::Active;
                                this.interface.favorites = mode == Filter::Favorites;
                                cx.notify();
                            })),
                    );
                }
                view.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .pb_1()
                        .gap_1()
                        .child(connection::input(&self.search, cx))
                        .when(searching, |row| {
                            row.child(
                                tool("clear-server-search", IconName::Close, t("Clear search"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.search
                                            .update(cx, |editor, cx| editor.clear(window, cx));
                                    })),
                            )
                        }),
                )
                .child(
                    filters
                        .child(div().flex_1())
                        .child(
                            Label::new(format!("{}", self.interface.directory.active.len()))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(t("Active"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
            })
            .child(body)
            .when_some(status, |view, (message, color)| {
                view.child(
                    h_flex()
                        .flex_none()
                        .p_2()
                        .gap_1()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .child(Label::new(message).size(LabelSize::Small).color(color)),
                        )
                        .when(registry.error.is_none(), |row| {
                            row.child(
                                tool("clear-server-message", IconName::Close, t("Dismiss"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.status = None;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
            })
            .child(
                h_flex()
                    .id("queue-summary")
                    .px_2()
                    .cursor_pointer()
                    .child(self.queue_status.clone())
                    .on_click(cx.listener(|this, _, window, cx| {
                        Queue::open(this.queue.clone(), this.workspace.clone(), window, cx)
                    })),
            )
    }
}
