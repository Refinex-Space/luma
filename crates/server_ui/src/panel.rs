mod directory;
mod presentation;

use super::*;
use crate::ops::GrantIntent;
use directory::{Directory, Filter, Row};
use gpui::{ScrollStrategy, UniformListScrollHandle, uniform_list};
use std::collections::HashSet;
use ui::PopoverMenuHandle;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, right_click_menu};

actions!(
    servers,
    [
        /// Focus the server search field.
        FindServer,
        /// Show actions for the selected server.
        ServerActions,
        /// Open the selected server in a new terminal tab.
        OpenTerminal,
        /// Open the selected server in a new split.
        SplitTerminal,
        /// Open the selected server's files.
        OpenFiles,
    ]
);

#[derive(Default)]
pub(super) struct PanelState {
    directory: Directory,
    tree_scroll: UniformListScrollHandle,
    results_scroll: UniformListScrollHandle,
    tree_selection: Option<Uuid>,
    disconnected: HashSet<Uuid>,
    selected_menu: PopoverMenuHandle<ContextMenu>,
    pub(super) favorites: bool,
    pub(super) terminal_number: usize,
}

#[derive(Clone, Copy)]
enum Operation {
    Open,
    ConfigureDiagnostics,
    TakeOver(bool),
    ForgetDiagnostics,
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
            || self.automation.command_ready(id)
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
            Operation::Open => {
                if !self.focus_remote_terminal(id, window, cx) && !self.terminal_pending(id) {
                    self.terminal(host, None, false, window, cx);
                }
            }
            Operation::TakeOver(pause) => {
                if pause {
                    self.automation.paused.insert(id);
                    if self.automation.has_waiters(id) {
                        self.pending.remove(&id);
                        self.automation.stop_waiting(id);
                    }
                    self.revoke_agent(id, cx);
                    self.status = Some((
                        t("Agent paused. Verify any remote work already sent.").into(),
                        Color::Warning,
                    ));
                } else {
                    self.automation.paused.remove(&id);
                    self.success(t("Agent access can be requested again"), cx);
                }
            }
            Operation::ConfigureDiagnostics => self.configure_diagnostics(id, window, cx),
            Operation::ForgetDiagnostics => self.forget_diagnostics(id, window, cx),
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
                    if self.forward_conflict(&host, cx) {
                        self.failed("This listening port is already used by another tunnel.", cx);
                        return;
                    }
                    let local_port = (rule.direction != server_core::host::Direction::Remote)
                        .then_some(rule.listen);
                    let message = format!("{}\n{flag} {spec}", host.target());
                    let choice = window.prompt(
                        PromptLevel::Warning,
                        t("Start this SSH tunnel?"),
                        Some(&message),
                        &[t("Cancel"), t("Start tunnel")],
                        cx,
                    );
                    cx.spawn_in(window, async move |this, cx| {
                        if choice.await != Ok(1) {
                            return;
                        }
                        let available = if let Some(port) = local_port {
                            cx.background_executor()
                                .spawn(async move {
                                    std::net::TcpListener::bind((
                                        std::net::Ipv4Addr::LOCALHOST,
                                        port,
                                    ))
                                    .is_ok()
                                })
                                .await
                        } else {
                            true
                        };
                        this.update_in(cx, |panel, window, cx| {
                            if panel
                                .host(id, cx)
                                .is_none_or(|current| current.session_id() != host.session_id())
                                || panel.tunnels.contains_key(&id)
                            {
                                return;
                            }
                            if !available {
                                panel.failed("The local listening port is unavailable.", cx);
                            } else if panel.forward_conflict(&host, cx) {
                                panel.failed(
                                    "This listening port is already used by another tunnel.",
                                    cx,
                                );
                            } else {
                                panel.tunnel(host, window, cx)
                            }
                        })
                        .log_err();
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
        let version = host.session_id();
        let mut ops = vec![
            (t("Open files"), IconName::FolderOpen, Operation::Files),
            (
                t("Open files in new tab"),
                IconName::Plus,
                Operation::NewFiles,
            ),
            (t("New SSH terminal"), IconName::Plus, Operation::Terminal),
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
            t("Open or focus terminal"),
            IconName::Terminal,
            Operation::Open,
        ));
        if saved {
            ops.push((
                t("Configure project diagnostics…"),
                IconName::AgentShield,
                Operation::ConfigureDiagnostics,
            ));
            if state.diagnostics_enabled(id, cx) {
                ops.push((
                    t("Revoke project diagnostics"),
                    IconName::AgentShieldAlert,
                    Operation::ForgetDiagnostics,
                ));
            }
        }
        let paused = state.automation.paused.contains(&id);
        if paused
            || state.grants.keys().any(|(host, _)| *host == id)
            || state.automation.has_waiters(id)
            || state.diagnostics_enabled(id, cx)
        {
            ops.push((
                if paused {
                    t("Resume Agent requests")
                } else {
                    t("Take over · pause Agent")
                },
                if paused {
                    IconName::AgentShield
                } else {
                    IconName::AgentShieldAlert
                },
                Operation::TakeOver(!paused),
            ));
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
        let bookmarks = state
            .links
            .get(&id)
            .filter(|link| link.endpoint.active() && !link.host.bookmarks.is_empty())
            .map(|link| (link.endpoint.clone(), link.host.bookmarks.clone()));
        let terminals = state
            .live_terminals(id, cx)
            .into_iter()
            .map(|tab| (tab.downgrade(), tab.read(cx).title()))
            .collect::<Vec<_>>();
        let title = if host.production {
            format!("{} · {}", t("Production"), host.target())
        } else {
            host.target()
        };
        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
            menu = menu.header(title);
            for (label, icon, op) in ops {
                if matches!(op, Operation::Edit) {
                    let panel = panel.clone();
                    let groups = groups.clone();
                    let version = version.clone();
                    menu = menu.submenu_with_icon(
                        t("Move to group"),
                        IconName::Folder,
                        move |mut menu, _, _| {
                            for group in
                                std::iter::once(String::new()).chain(groups.iter().cloned())
                            {
                                let version = version.clone();
                                let panel = panel.clone();
                                menu =
                                    menu.entry(groups::label(&group), None, move |window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            if panel.target_visible(id, &version, cx) {
                                                panel.move_to_group(id, group.clone(), window, cx)
                                            } else {
                                                panel.failed("Server list changed. Try again.", cx)
                                            }
                                        })
                                    });
                            }
                            menu
                        },
                    );
                }
                if matches!(
                    op,
                    Operation::ConfigureDiagnostics | Operation::Disconnect | Operation::Remove
                ) {
                    menu = menu.separator()
                }
                let target = panel.clone();
                let version = version.clone();
                menu = menu.item(ContextMenuEntry::new(label).icon(icon).handler(
                    move |window, cx| {
                        target.update(cx, |panel, cx| {
                            panel.guarded_action(id, &version, op, window, cx)
                        })
                    },
                ));
            }
            if !terminals.is_empty() {
                menu = menu.submenu_with_icon(
                    t("Active terminals"),
                    IconName::TerminalAlt,
                    move |mut menu, _, _| {
                        for tab in &terminals {
                            let (terminal, name) = tab.clone();
                            menu = menu.entry(name, None, move |window, cx| {
                                if let Some(terminal) = terminal.upgrade() {
                                    shell::activate(&terminal, window, cx);
                                }
                            });
                        }
                        menu
                    },
                );
            }
            if let Some((endpoint, bookmarks)) = bookmarks {
                let owner = panel.downgrade();
                menu = menu.submenu_with_icon(
                    t("Bookmarks"),
                    IconName::Star,
                    move |mut menu, _, _| {
                        for path in &bookmarks {
                            let owner = owner.clone();
                            let endpoint = endpoint.clone();
                            let path = path.clone();
                            menu =
                                menu.entry(path.display().to_string(), None, move |window, cx| {
                                    browser::open_with_mode(
                                        owner.clone(),
                                        endpoint.clone(),
                                        Some(path.clone()),
                                        browser::OpenMode::Folder,
                                        window,
                                        cx,
                                    )
                                });
                        }
                        menu
                    },
                );
            }
            menu
        }))
    }

    fn layouts(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let panel = cx.weak_entity();
        PopoverMenu::new("server-layouts")
            .trigger_with_tooltip(
                IconButton::new("layouts", IconName::Ellipsis)
                    .aria_label(t("More actions"))
                    .icon_size(IconSize::Small),
                Tooltip::text(t("More actions")),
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
                    let create = panel.clone();
                    let transfers = panel.clone();
                    menu = menu
                        .item(
                            ContextMenuEntry::new(t("New group"))
                                .icon(IconName::FolderAdd)
                                .handler(move |window, cx| {
                                    groups::show(create.clone(), None, window, cx)
                                }),
                        )
                        .item(
                            ContextMenuEntry::new(t("Transfer queue"))
                                .icon(IconName::ArrowRightLeft)
                                .handler(move |window, cx| {
                                    let state = transfers.read(cx);
                                    Queue::open(
                                        state.queue.clone(),
                                        state.workspace.clone(),
                                        window,
                                        cx,
                                    );
                                }),
                        )
                        .separator()
                        .header(t("Terminal layouts"))
                        .entry(t("Save terminal layout"), None, move |window, cx| {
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
                        });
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
}
impl ServerPanel {
    pub(super) fn disconnect_summary(&self, id: Uuid, cx: &App) -> String {
        format!(
            "{} {} · {} {} · {} {} · {} {}",
            t("Active terminals"),
            self.live_terminals(id, cx).len(),
            t("Port forwarding"),
            usize::from(self.tunnels.contains_key(&id)),
            t("Agent connections"),
            self.grants.keys().filter(|(host, _)| *host == id).count()
                + usize::from(self.automation.command_ready(id)),
            t("Running jobs"),
            self.automation.running_jobs(id)
        )
    }

    pub(super) fn mark_disconnected(&mut self, id: Uuid) {
        self.interface.disconnected.insert(id);
    }

    fn target_visible(&self, id: Uuid, version: &str, cx: &App) -> bool {
        self.interface.directory.position(Some(id)).is_some()
            && self
                .host(id, cx)
                .is_some_and(|host| host.session_id() == version)
    }

    fn guarded_action(
        &mut self,
        id: Uuid,
        version: &str,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_directory(cx);
        if self.target_visible(id, version, cx) {
            self.action(id, operation, window, cx);
        } else {
            self.failed("Server list changed. Try again.", cx);
        }
    }

    fn filter(&self) -> Filter {
        if self.connected_only {
            Filter::Active
        } else if self.recent {
            Filter::Recent
        } else if self.interface.favorites {
            Filter::Favorites
        } else {
            Filter::All
        }
    }

    fn scroll_handle(&self) -> &UniformListScrollHandle {
        if self.interface.directory.query.is_empty() && self.filter() == Filter::All {
            &self.interface.tree_scroll
        } else {
            &self.interface.results_scroll
        }
    }

    fn refresh_directory(&mut self, cx: &App) {
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let filter = self.filter();
        let state = &mut self.interface;
        let directory = &mut state.directory;
        let rebuilt = directory.rebuild_if_needed(self.registry.read(cx), &self.temporary);
        let changed = query != directory.query || filter != directory.filter;
        let was_tree = directory.query.is_empty() && directory.filter == Filter::All;
        let is_tree = query.is_empty() && filter == Filter::All;
        if was_tree && !is_tree {
            state.tree_selection = self.selected;
        }
        let active = directory
            .records
            .keys()
            .copied()
            .filter(|id| {
                self.links
                    .get(id)
                    .is_some_and(|link| link.endpoint.active())
                    || self.automation.command_ready(*id)
                    || self.tunnels.contains_key(id)
            })
            .chain(self.terminals.iter().filter_map(|(host, tab)| {
                tab.upgrade()
                    .is_some_and(|tab| tab.read(cx).live())
                    .then_some(*host)
            }))
            .collect::<HashSet<_>>();
        state
            .disconnected
            .extend(directory.active.difference(&active).copied());
        state
            .disconnected
            .retain(|id| !active.contains(id) && directory.records.contains_key(id));
        directory.filter_rows(query, filter, active, &self.folded, rebuilt);
        if changed && is_tree {
            self.selected = state
                .tree_selection
                .take()
                .filter(|id| directory.position(Some(*id)).is_some());
        } else if !is_tree && (changed || directory.position(self.selected).is_none()) {
            self.selected = directory.rows.iter().find_map(Row::host);
            state.results_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
    }

    fn navigate(&mut self, reverse: bool, from_edge: bool, cx: &mut Context<Self>) {
        if connection::composing(&self.search, cx) {
            cx.propagate();
            return;
        }
        self.refresh_directory(cx);
        let current = if from_edge { None } else { self.selected };
        if let Some((index, id)) = self.interface.directory.next(current, reverse) {
            self.selected = Some(id);
            self.scroll_handle()
                .scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn confirm_visible(
        &mut self,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if connection::composing(&self.search, cx) {
            cx.propagate();
            return;
        }
        self.refresh_directory(cx);
        if let Some(id) = self.selected
            && self.interface.directory.position(Some(id)).is_some()
        {
            self.action(id, operation, window, cx);
        }
    }

    fn selected_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_directory(cx);
        let Some(index) = self.interface.directory.position(self.selected) else {
            return;
        };
        let selected = self.selected;
        self.interface.selected_menu = Default::default();
        self.scroll_handle()
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
        let panel = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            if let Some(panel) = panel.upgrade()
                && selected == panel.read(cx).selected
            {
                let handle = panel.read(cx).interface.selected_menu.clone();
                handle.show(window, cx);
            }
        });
    }

    fn directory_row(
        &self,
        index: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let directory = &self.interface.directory;
        Some(match directory.rows.get(index)? {
            Row::Host(id) => self.host_row(directory.records.get(id)?, window, cx),
            Row::Group(name, total) => self.group_row(name, *total, cx),
            Row::Temporary => h_flex()
                .h_7()
                .px_2()
                .child(
                    Label::new(t("Quick connect"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
        })
    }
}

#[cfg(test)]
mod tests;
