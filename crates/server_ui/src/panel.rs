use super::*;
use crate::ops::GrantIntent;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, right_click_menu};

#[derive(Clone, Copy)]
enum Operation {
    Files,
    NewFiles,
    Terminal,
    Split,
    Edit,
    Duplicate,
    Favorite,
    Grant(GrantIntent),
    Audit,
    Test,
    Remove,
    Disconnect,
    Forward,
    Project,
}

fn tool(id: impl Into<gpui::ElementId>, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

impl ServerPanel {
    fn is_live(&self, id: Uuid, cx: &App) -> bool {
        self.links.get(&id).is_some_and(|l| l.endpoint.active())
            || self.tunnels.contains_key(&id)
            || self
                .terminals
                .iter()
                .any(|(h, w)| *h == id && w.upgrade().is_some_and(|s| s.read(cx).live()))
    }
    fn action(
        &mut self,
        id: Uuid,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host(id, cx) else {
            return;
        };
        self.selected = Some(id);
        self.status = None;
        match operation {
            Operation::NewFiles => {
                if let Some(link) = self.links.get(&id).filter(|link| link.endpoint.active()) {
                    browser::open(
                        cx.weak_entity(),
                        link.endpoint.clone(),
                        (!host.directory.is_empty()).then(|| PathBuf::from(&host.directory)),
                        window,
                        cx,
                    )
                } else {
                    self.connect(host, true, window, cx);
                }
            }
            Operation::Files | Operation::Test => {
                self.connect(host, matches!(operation, Operation::Files), window, cx)
            }
            Operation::Terminal | Operation::Split => self.terminal(
                host,
                None,
                matches!(operation, Operation::Split),
                window,
                cx,
            ),
            Operation::Edit | Operation::Duplicate => {
                let saved = self
                    .registry
                    .read(cx)
                    .catalog
                    .hosts
                    .iter()
                    .find(|h| h.id == id)
                    .cloned()
                    .unwrap_or(host);
                if matches!(operation, Operation::Duplicate) {
                    connection::duplicate(cx.entity(), saved, window, cx)
                } else {
                    connection::show(cx.entity(), Some(saved), false, window, cx)
                }
            }
            Operation::Favorite => {
                self.change(
                    |catalog| {
                        if let Some(item) = catalog.hosts.iter_mut().find(|item| item.id == id) {
                            item.favorite = !item.favorite
                        }
                    },
                    cx,
                );
            }
            Operation::Project => {
                if let Some(path) = self
                    .links
                    .get(&id)
                    .map(|link| link.endpoint.home().to_owned())
                    .or_else(|| {
                        (!host.directory.is_empty()).then(|| PathBuf::from(&host.directory))
                    })
                {
                    self.open_project(host, path, window, cx);
                } else {
                    self.failed("Open Files and choose a remote folder first.", cx)
                }
            }
            Operation::Grant(intent) => intent.apply(self, None, window, cx),
            Operation::Audit => self.show_ops_audit(id, window, cx),
            Operation::Forward => {
                if self.tunnels.contains_key(&id) {
                    self.tunnel(host, window, cx)
                } else if let Some(rule) = &host.tunnel
                    && let Ok((flag, spec)) = rule.spec()
                {
                    let message = format!("{}\n{flag} {spec}", host.target());
                    let choice = window.prompt(
                        PromptLevel::Warning,
                        t("Start this SSH tunnel?"),
                        Some(&message),
                        &[t("Cancel"), t("Start tunnel")],
                        cx,
                    );
                    cx.spawn_in(window, async move |this, cx| {
                        if choice.await == Ok(1) {
                            this.update_in(cx, |panel, window, cx| {
                                if panel
                                    .host(id, cx)
                                    .is_some_and(|h| h.session_id() == host.session_id())
                                    && !panel.tunnels.contains_key(&id)
                                {
                                    panel.tunnel(host, window, cx)
                                }
                            })
                            .log_err();
                        }
                    })
                    .detach();
                }
            }
            Operation::Disconnect => self.confirm_disconnect(id, window, cx),
            Operation::Remove => {
                let detail = format!(
                    "{}\n{}",
                    host.target(),
                    t(
                        "The local profile and saved password will be removed. Files on the server will stay intact."
                    )
                );
                let choice = window.prompt(
                    PromptLevel::Warning,
                    t("Remove this server?"),
                    Some(&detail),
                    &[t("Cancel"), t("Remove")],
                    cx,
                );
                cx.spawn(async move |this, cx| {
                    if choice.await == Ok(1) {
                        this.update(cx, |this, cx| {
                            if this
                                .host(id, cx)
                                .is_none_or(|h| h.session_id() != host.session_id())
                            {
                                return;
                            }
                            if this.temporary.iter().any(|h| h.id == id) {
                                this.disconnect(id, cx);
                                this.temporary.retain(|h| h.id != id);
                            } else {
                                this.change(|cat| cat.remove(id), cx);
                            }
                        })
                        .log_err();
                    }
                })
                .detach();
            }
        }
        cx.notify()
    }
    pub(super) fn host_menu(
        panel: Entity<Self>,
        id: Uuid,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let state = panel.read(cx);
        let host = state.host(id, cx)?;
        let saved = !state.temporary.iter().any(|temp| temp.id == id);
        let mut ops = vec![
            (t("Open files"), IconName::FolderOpen, Operation::Files),
            (
                t("Open files in new tab"),
                IconName::Plus,
                Operation::NewFiles,
            ),
            (t("SSH terminal"), IconName::Terminal, Operation::Terminal),
            (t("Split SSH terminal"), IconName::Split, Operation::Split),
            (
                t("Test SFTP connection"),
                IconName::RotateCw,
                Operation::Test,
            ),
            (
                t("Open remote project"),
                IconName::FileTree,
                Operation::Project,
            ),
        ];
        if host.tunnel.is_some() {
            ops.push((
                if state.tunnels.contains_key(&id) {
                    t("Stop tunnel")
                } else {
                    t("Start tunnel")
                },
                IconName::Link,
                Operation::Forward,
            ))
        }
        if let Some(intent) = GrantIntent::capture(state, id, cx) {
            ops.push((intent.label(), IconName::Sparkle, Operation::Grant(intent)))
        }
        ops.push((
            t("Agent activity"),
            IconName::HistoryRerun,
            Operation::Audit,
        ));
        if saved {
            ops.push((
                if host.favorite {
                    t("Remove from favorites")
                } else {
                    t("Add to favorites")
                },
                IconName::Star,
                Operation::Favorite,
            ));
            ops.push((t("Edit server"), IconName::Pencil, Operation::Edit));
        }
        ops.push((
            if saved {
                t("Duplicate server")
            } else {
                t("Save server…")
            },
            IconName::Copy,
            Operation::Duplicate,
        ));
        if state.is_live(id, cx) || state.pending.contains_key(&id) || state.terminal_pending(id) {
            ops.push((t("Disconnect"), IconName::Power, Operation::Disconnect));
        }
        ops.push((t("Remove server"), IconName::Trash, Operation::Remove));
        let groups = state.registry.read(cx).catalog.group_names();
        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (label, icon, op) in ops {
                if matches!(op, Operation::Edit) {
                    let panel = panel.clone();
                    let groups = groups.clone();
                    menu = menu.submenu_with_icon(
                        t("Move to group"),
                        IconName::Folder,
                        move |mut menu, _, _| {
                            for group in
                                std::iter::once(String::new()).chain(groups.iter().cloned())
                            {
                                let panel = panel.clone();
                                menu =
                                    menu.entry(groups::label(&group), None, move |window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.move_to_group(id, group.clone(), window, cx)
                                        })
                                    });
                            }
                            menu
                        },
                    );
                }
                if matches!(
                    op,
                    Operation::Audit | Operation::Disconnect | Operation::Remove
                ) {
                    menu = menu.separator()
                }
                let target = panel.clone();
                menu = menu.item(ContextMenuEntry::new(label).icon(icon).handler(
                    move |window, cx| {
                        target.update(cx, |panel, cx| panel.action(id, op, window, cx))
                    },
                ));
            }
            menu
        }))
    }

    fn layouts(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let panel = cx.weak_entity();
        PopoverMenu::new("server-layouts")
            .trigger_with_tooltip(
                IconButton::new("layouts", IconName::Ellipsis).icon_size(IconSize::Small),
                Tooltip::text(t("Terminal layouts")),
            )
            .menu(move |window, cx| {
                let panel = panel.upgrade()?;
                let state = panel.read(cx);
                let catalog = &state.registry.read(cx).catalog;
                let layouts = catalog.layouts.clone();
                let connections = state
                    .terminals
                    .iter()
                    .filter_map(|(id, weak)| {
                        (weak.upgrade().is_some_and(|shell| shell.read(cx).live())
                            && catalog.hosts.iter().any(|h| h.id == *id))
                        .then_some(*id)
                    })
                    .take(12)
                    .collect::<Vec<_>>();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let save = panel.clone();
                    menu = menu.header(t("Terminal layouts")).entry(
                        t("Save terminal layout"),
                        None,
                        move |window, cx| {
                            if connections.is_empty() {
                                save.update(cx, |this, cx| {
                                    this.failed("Open a saved server terminal first.", cx)
                                });
                            } else {
                                shell::SavePreset::show(
                                    save.clone(),
                                    Some(connections.clone()),
                                    window,
                                    cx,
                                )
                            }
                        },
                    );
                    for (name, ids) in layouts {
                        let open = panel.clone();
                        let remove = panel.clone();
                        menu = menu
                            .entry(name.clone(), None, move |window, cx| {
                                open.update(cx, |this, cx| {
                                    let hosts = ids
                                        .iter()
                                        .filter_map(|id| this.host(*id, cx))
                                        .collect::<Vec<_>>();
                                    this.restore_layout(hosts, window, cx)
                                })
                            })
                            .entry(
                                format!("{} · {}", t("Remove"), name),
                                None,
                                move |_, cx| {
                                    remove.update(cx, |this, cx| {
                                        this.change(
                                            |catalog| {
                                                catalog.layouts.remove(&name);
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

    fn host_row(&self, host: &Host, index: usize, cx: &Context<Self>) -> AnyElement {
        let id = host.id;
        let live = self.is_live(id, cx);
        let pending = self.pending.contains_key(&id) || self.terminal_pending(id);
        let selected = self.selected == Some(id);
        let panel = cx.entity();
        let other = panel.clone();
        let server_color = if host.production {
            Color::Warning
        } else if live {
            Color::Success
        } else {
            Color::Muted
        };
        let title = host.title().to_owned();
        let target = host.target();
        let row = h_flex()
            .w_full()
            .flex_none()
            .min_w_0()
            .gap_1()
            .items_start()
            .pr_1()
            .when(self.recent || self.connected_only, |row| row.pl_2())
            .when(!self.recent && !self.connected_only, |row| row.pl_6())
            .py_0p5()
            .rounded_md()
            .id(("ssh-host", index))
            .when(selected, |row| row.bg(cx.theme().colors().element_selected))
            .when(!selected, |row| {
                row.hover(|s| s.bg(cx.theme().colors().element_hover))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .items_start()
                    .id(("ssh-target", index))
                    .cursor_pointer()
                    .tooltip(Tooltip::text(format!(
                        "{} · {}",
                        host.title(),
                        host.target()
                    )))
                    .child(
                        h_flex().flex_none().h_5().child(
                            Icon::new(if host.favorite {
                                IconName::StarFilled
                            } else {
                                IconName::Server
                            })
                            .color(server_color)
                            .size(IconSize::Small),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap_1()
                                    .h_5()
                                    .child(Label::new(title).size(LabelSize::Small).truncate())
                                    .when(host.production, |r| {
                                        r.child(
                                            Label::new(t("Production"))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                    }),
                            )
                            .child(
                                Label::new(if pending {
                                    t("Connecting…").to_owned()
                                } else {
                                    target
                                })
                                .color(Color::Muted)
                                .size(LabelSize::XSmall)
                                .truncate(),
                            ),
                    )
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            this.selected = Some(id);
                            if event.click_count() > 1 {
                                this.action(id, Operation::Files, window, cx)
                            }
                            cx.notify();
                        }),
                    ),
            )
            .when(pending, |row| {
                row.child(
                    tool(
                        ("stop-login", index),
                        IconName::Stop,
                        t("Cancel connection"),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pending.remove(&id);
                        this.cancel_terminal_start(id, cx);
                        this.status = None;
                        cx.notify();
                    })),
                )
            })
            .when(!pending, |row| {
                row.child(
                    tool(("ssh-files", index), IconName::Folder, t("Open files")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.action(id, Operation::Files, window, cx)
                        }),
                    ),
                )
                .child(
                    tool(("ssh-shell", index), IconName::Terminal, t("SSH terminal")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.action(id, Operation::Terminal, window, cx)
                        }),
                    ),
                )
            })
            .child(
                PopoverMenu::new(("ssh-host-menu", index))
                    .trigger_with_tooltip(
                        IconButton::new(("ssh-more", index), IconName::Ellipsis)
                            .icon_size(IconSize::Small),
                        Tooltip::text(t("Server actions")),
                    )
                    .menu(move |window, cx| Self::host_menu(panel.clone(), id, window, cx)),
            );
        let mut body = v_flex().flex_none().w_full().child(
            right_click_menu(("ssh-ctx", index))
                .trigger(move |_, _, _| row)
                .maybe_menu(move |window, cx| Self::host_menu(other.clone(), id, window, cx)),
        );
        if let Some(link) = self.links.get(&id).filter(|link| link.endpoint.active()) {
            let intent = GrantIntent::capture(self, id, cx);
            body = body.child(
                h_flex()
                    .min_w_0()
                    .when(self.recent || self.connected_only, |r| r.pl_2())
                    .when(!self.recent && !self.connected_only, |r| r.pl_6())
                    .pr_1()
                    .gap_1()
                    .child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::XSmall)
                            .color(Color::Success),
                    )
                    .child(
                        Label::new("SFTP")
                            .size(LabelSize::XSmall)
                            .color(Color::Success),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(
                            ("ssh-agent", index),
                            intent.map_or(t("Add server to Agent"), GrantIntent::label),
                        )
                        .disabled(intent.is_none())
                        .label_size(LabelSize::XSmall)
                        .start_icon(Icon::new(IconName::Sparkle).size(IconSize::XSmall).color(
                            if intent.is_some_and(GrantIntent::granted) {
                                Color::Accent
                            } else {
                                Color::Muted
                            },
                        ))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if let Some(intent) = intent {
                                    intent.apply(this, None, window, cx)
                                }
                            },
                        )),
                    )
                    .child(
                        tool(("ssh-stop", index), IconName::Power, t("Disconnect")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.confirm_disconnect(id, window, cx)
                            }),
                        ),
                    ),
            );
            if selected {
                for (n, path) in link.host.bookmarks.iter().enumerate() {
                    let path = path.clone();
                    let endpoint = link.endpoint.clone();
                    body = body.child(
                        h_flex()
                            .pl_6()
                            .pr_1()
                            .py_0p5()
                            .gap_1()
                            .id(format!("ssh-star-{index}-{n}"))
                            .cursor_pointer()
                            .hover(|s| s.bg(cx.theme().colors().element_hover))
                            .child(Icon::new(IconName::Star).size(IconSize::XSmall))
                            .child(
                                Label::new(path.display().to_string())
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                            .on_click(cx.listener(move |_, _, window, cx| {
                                browser::open_with_mode(
                                    cx.weak_entity(),
                                    endpoint.clone(),
                                    Some(path.clone()),
                                    browser::OpenMode::Folder,
                                    window,
                                    cx,
                                )
                            })),
                    );
                }
            }
        }
        if let Some(tunnel) = self.tunnels.get(&id) {
            body = body.child(
                h_flex()
                    .when(self.recent || self.connected_only, |r| r.pl_2())
                    .when(!self.recent && !self.connected_only, |r| r.pl_6())
                    .gap_1()
                    .child(
                        Icon::new(IconName::Link)
                            .color(if tunnel.ready {
                                Color::Success
                            } else {
                                Color::Muted
                            })
                            .size(IconSize::Small),
                    )
                    .child(
                        Label::new(tunnel.label.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        tool(("stop-tunnel", index), IconName::Stop, t("Stop tunnel")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.action(id, Operation::Forward, window, cx)
                            }),
                        ),
                    ),
            );
        }
        body.into_any_element()
    }
}
impl Render for ServerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let registry = self.registry.read(cx);
        let enabled = registry.loaded && !registry.saving;
        let query = self.search.read(cx).text(cx).to_lowercase();
        let mut records: Vec<_> = self
            .temporary
            .iter()
            .cloned()
            .chain(
                registry
                    .catalog
                    .hosts
                    .iter()
                    .map(|h| registry.catalog.resolved(h)),
            )
            .filter(|host| {
                format!(
                    "{} {} {} {}",
                    host.title(),
                    host.target(),
                    groups::label(&host.group),
                    host.tags
                )
                .to_lowercase()
                .contains(query.trim())
            })
            .collect();
        let active_count = records
            .iter()
            .filter(|host| self.is_live(host.id, cx))
            .count();
        if self.connected_only {
            records.retain(|host| self.is_live(host.id, cx));
        } else if self.recent {
            records.retain(|host| host.last_used > 0);
        }
        let names = registry.catalog.group_names();
        let empty =
            names.is_empty() && self.temporary.is_empty() && registry.catalog.hosts.is_empty();
        let mut body = v_flex()
            .id("servers-list")
            .overflow_y_scroll()
            .px_1()
            .min_h_0()
            .flex_1();
        let mut displayed = false;
        if self.recent || self.connected_only {
            records.sort_by_key(|h| std::cmp::Reverse(h.last_used));
            displayed = !records.is_empty();
            for (i, host) in records.iter().enumerate() {
                body = body.child(self.host_row(host, i, cx));
            }
        } else {
            let temporary_ids = self
                .temporary
                .iter()
                .map(|h| h.id)
                .collect::<std::collections::HashSet<_>>();
            let mut grouped = std::collections::BTreeMap::<String, Vec<Host>>::new();
            let mut temporary = Vec::new();
            for record in records {
                if temporary_ids.contains(&record.id) {
                    temporary.push(record)
                } else {
                    grouped
                        .entry(record.group.clone())
                        .or_default()
                        .push(record)
                }
            }
            let mut index = 0;
            if !temporary.is_empty() {
                displayed = true;
                body = body.child(
                    div().px_2().py_1().child(
                        Label::new(t("Quick connect"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                );
                for host in temporary {
                    body = body.child(self.host_row(&host, index, cx));
                    index += 1;
                }
            }
            for (i, name) in std::iter::once(String::new()).chain(names).enumerate() {
                let mut members = grouped.remove(&name).unwrap_or_default();
                if !query.trim().is_empty()
                    && members.is_empty()
                    && !groups::label(&name).to_lowercase().contains(query.trim())
                {
                    continue;
                }
                if !registry.loaded {
                    break;
                }
                displayed = true;
                body = body.child(self.group_row(&name, i, members.len(), cx));
                if !self.is_folded(&name, cx) {
                    members.sort_by_key(|h| (!h.favorite, h.title().to_lowercase()));
                    for host in members {
                        body = body.child(self.host_row(&host, index, cx));
                        index += 1;
                    }
                }
            }
        }
        if empty && registry.loaded {
            body = body.child(
                v_flex()
                    .flex_none()
                    .px_2()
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
                        Button::new("empty-create-group", t("New group"))
                            .start_icon(Icon::new(IconName::FolderAdd).size(IconSize::Small))
                            .disabled(!enabled)
                            .on_click(cx.listener(|_, _, window, cx| {
                                groups::show(cx.entity(), None, window, cx)
                            })),
                    )
                    .child(
                        Button::new("temp-ssh", t("Quick connect"))
                            .start_icon(Icon::new(IconName::BoltOutlined).size(IconSize::Small))
                            .on_click(cx.listener(|_, _, window, cx| {
                                connection::show(cx.entity(), None, true, window, cx)
                            })),
                    ),
            );
        } else if !displayed && registry.loaded {
            body = body.child(
                div().p_2().child(
                    Label::new(if !query.trim().is_empty() {
                        t("No matching servers")
                    } else if self.connected_only {
                        t("No active connections")
                    } else {
                        t("No recent servers")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                ),
            );
        }
        let status = registry
            .error
            .clone()
            .map(|s| (s, Color::Error))
            .or_else(|| self.status.clone());
        v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("Servers")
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
                        tool("ssh-quick", IconName::BoltOutlined, t("Quick connect")).on_click(
                            cx.listener(|_, _, window, cx| {
                                connection::show(cx.entity(), None, true, window, cx)
                            }),
                        ),
                    )
                    .child(
                        tool("new-server-group", IconName::FolderAdd, t("New group"))
                            .disabled(!enabled)
                            .on_click(cx.listener(|_, _, window, cx| {
                                groups::show(cx.entity(), None, window, cx)
                            })),
                    )
                    .child(
                        tool("ssh-new", IconName::Plus, t("New server"))
                            .disabled(!enabled)
                            .on_click(cx.listener(|_, _, window, cx| {
                                connection::show(cx.entity(), None, false, window, cx)
                            })),
                    )
                    .child(self.layouts(cx)),
            )
            .when(!empty, |v| {
                v.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .pb_1()
                        .child(connection::input(&self.search, cx)),
                )
            })
            .when(!empty, |panel| {
                let mut filters = h_flex().px_2().pb_1().gap_1().flex_none();
                for (id, label, recent, connected) in [
                    ("all-servers", t("All").to_owned(), false, false),
                    (
                        "active-servers",
                        format!("{} {active_count}", t("Active")),
                        false,
                        true,
                    ),
                    ("recent-servers", t("Recent").to_owned(), true, false),
                ] {
                    let selected = self.recent == recent && self.connected_only == connected;
                    filters = filters.child(
                        Button::new(id, label)
                            .label_size(LabelSize::Small)
                            .toggle_state(selected)
                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.recent = recent;
                                this.connected_only = connected;
                                cx.notify();
                            })),
                    );
                }
                panel.child(filters)
            })
            .child(body)
            .when_some(status, |v, (message, color)| {
                v.child(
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
                        .child(
                            tool("clear-server-message", IconName::Close, t("Dismiss")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.status = None;
                                    cx.notify()
                                }),
                            ),
                        ),
                )
            })
            .child(
                h_flex()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .min_h_9()
                    .flex_none()
                    .flex_wrap()
                    .px_2()
                    .py_1()
                    .justify_between()
                    .child(
                        Button::new("transfers", t("Transfer queue"))
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::ArrowRightLeft).size(IconSize::Small))
                            .on_click(cx.listener(|this, _, window, cx| {
                                Queue::open(this.queue.clone(), this.workspace.clone(), window, cx)
                            })),
                    )
                    .child(self.queue_status.clone()),
            )
    }
}
