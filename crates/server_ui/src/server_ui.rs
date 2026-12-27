mod browser;
mod connection;
mod groups;
mod ops;
#[cfg(test)]
mod ops_integration;
mod panel;
mod queue;
mod shell;
mod transport;
#[cfg(all(test, target_os = "macos"))]
mod visual;

use anyhow::{Context as _, Result, anyhow, ensure};
use db::kvp::KeyValueStore;
use editor::Editor;
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, Global, PromptLevel, Task, WeakEntity,
    actions,
};
use gpui_tokio::Tokio;
use server_core::{
    Endpoint,
    host::{Auth, Catalog, Host},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use ui::{TintColor, Tooltip, prelude::*, t};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use ops::share_selection;
use queue::Queue;
use transport::{Link, TunnelSession};

actions!(
    servers,
    [
        /// Show the SSH and SFTP servers panel.
        ToggleFocus,
        /// Add an SSH server.
        NewServer,
        /// Create an empty server group.
        NewGroup,
        /// Open the file transfer queue.
        OpenTransfers,
        /// Review verified hosts for project-scoped Agent diagnostics.
        ProjectDiagnostics,
        /// Open a temporary SSH or SFTP connection.
        QuickConnect,
    ]
);

const STORE: &str = "luma.servers.v1";

fn local_staging_notice() -> &'static str {
    t(
        "On Windows, temporary files can inherit folder permissions. Choose a private folder for sensitive files.",
    )
}

struct Servers(Entity<Registry>);
impl Global for Servers {}

struct Registry {
    bindings: Vec<ops::automation::Binding>,
    saving_bindings: bool,
    catalog: Catalog,
    queue: Entity<Queue>,
    loaded: bool,
    saving: bool,
    error: Option<String>,
    right: bool,
    generation: u64,
}

impl Registry {
    fn global(cx: &mut App) -> Entity<Self> {
        if let Some(service) = cx.try_global::<Servers>() {
            return service.0.clone();
        }
        let queue = cx.new(Queue::new);
        let entity = cx.new(|cx: &mut Context<Self>| {
            let store = KeyValueStore::global(cx);
            let load = cx.background_spawn(async move {
                let value = store.read_kvp(STORE)?.unwrap_or_else(|| "{}".into());
                let mut catalog: Catalog = serde_json::from_str(&value)?;
                catalog.groups = catalog.group_names();
                catalog.validate()?;
                anyhow::Ok((
                    catalog,
                    serde_json::from_str::<Vec<ops::automation::Binding>>(
                        &store
                            .read_kvp(ops::automation::STORE_KEY)?
                            .unwrap_or_else(|| "[]".into()),
                    )?,
                    store
                        .read_kvp("luma.servers.right")?
                        .is_some_and(|v| v == "true"),
                ))
            });
            cx.spawn(async move |this, cx| {
                let result = load.await;
                this.update(cx, |this, cx| {
                    match result {
                        Ok((catalog, bindings, right)) => {
                            this.bindings = bindings;
                            this.catalog = catalog;
                            this.loaded = true;
                            this.right = right;
                        }
                        Err(_) => {
                            this.error = Some(
                                t("Could not load servers. Saved data was left intact.").into(),
                            )
                        }
                    }
                    cx.notify();
                })
                .log_err();
            })
            .detach();
            Registry {
                catalog: Catalog::default(),
                bindings: Vec::new(),
                saving_bindings: false,
                queue,
                loaded: false,
                saving: false,
                error: None,
                right: false,
                generation: 0,
            }
        });
        cx.set_global(Servers(entity.clone()));
        entity
    }
    fn change(&mut self, change: impl FnOnce(&mut Catalog), cx: &mut Context<Self>) -> Result<()> {
        ensure!(
            self.loaded && !self.saving,
            "Wait for the server list to finish saving."
        );
        let mut next = self.catalog.clone();
        change(&mut next);
        next.groups = next.group_names();
        next.validate()?;
        let data = serde_json::to_string(&next).context("Could not save servers")?;
        self.saving = true;
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |this, cx| {
            let saved = store.write_kvp(STORE.into(), data).await;
            let cleanup = this.update(cx, |this, cx| {
                this.saving = false;
                cx.notify();
                if saved.is_err() {
                    this.error = Some(t("Could not save servers").into());
                    return Vec::new();
                }
                let retired = this
                    .catalog
                    .hosts
                    .iter()
                    .filter(|h| h.remember)
                    .filter(|h| {
                        !next.hosts.iter().any(|item| {
                            item.remember && item.credential_key() == h.credential_key()
                        })
                    })
                    .map(Host::credential_key)
                    .collect();
                this.generation += 1;
                this.catalog = next;
                this.error = None;
                retired
            });
            for key in cleanup? {
                if transport::keychain(cx)
                    .delete_credentials(&key, cx)
                    .await
                    .is_err()
                {
                    this.update(cx, |this, cx| {
                        this.error =
                            Some(t("Remove the old credential from your system keychain").into());
                        cx.notify()
                    })?;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
        cx.notify();
        Ok(())
    }
}

pub struct ServerPanel {
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) queue: Entity<Queue>,
    queue_status: Entity<queue::QueueStatus>,
    registry: Entity<Registry>,
    focus: FocusHandle,
    search: Entity<Editor>,
    interface: panel::PanelState,
    temporary: Vec<Host>,
    selected: Option<Uuid>,
    links: HashMap<Uuid, Link>,
    automation: ops::automation::Sessions,
    tunnels: HashMap<Uuid, TunnelSession>,
    terminals: Vec<(Uuid, WeakEntity<shell::ShellTab>)>,
    terminal_starts: HashMap<Uuid, shell::TerminalStart>,
    pending: HashMap<Uuid, (String, Task<()>)>,
    grants: HashMap<(Uuid, gpui::EntityId), ops::Grant>,
    status: Option<(String, Color)>,
    folded: std::collections::HashSet<String>,
    folded_results: std::collections::HashSet<String>,
    recent: bool,
    connected_only: bool,
    local_bookmarks: Vec<PathBuf>,
}

pub fn add_to_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace.project().read(cx).is_via_collab() {
        return;
    }
    let owner = cx.weak_entity();
    let registry = Registry::global(cx);
    let search = connection::field("", t("Find servers or tags"), window, cx);
    let queue = registry.read(cx).queue.clone();
    let local_bookmarks = registry.read(cx).catalog.local_bookmarks.clone();
    let panel = cx.new(|cx| {
        cx.observe(&registry, |this: &mut ServerPanel, _, cx| {
            this.refresh_catalog(cx)
        })
        .detach();
        cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, editor::EditorEvent::Edited { .. }) {
                this.folded_results.clear();
                cx.notify();
            }
        })
        .detach();
        ServerPanel {
            workspace: owner,
            registry,
            queue_status: cx.new(|cx| queue::QueueStatus::new(queue.clone(), cx)),
            queue,
            focus: cx.focus_handle(),
            search,
            interface: Default::default(),
            temporary: Vec::new(),
            selected: None,
            links: HashMap::new(),
            automation: Default::default(),
            tunnels: HashMap::new(),
            terminals: Vec::new(),
            terminal_starts: HashMap::new(),
            pending: HashMap::new(),
            grants: HashMap::new(),
            status: None,
            folded: Default::default(),
            folded_results: Default::default(),
            recent: false,
            connected_only: false,
            local_bookmarks,
        }
    });
    ops::register(cx);
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<ServerPanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &panel::FindServer, window, cx| {
        if let Some(panel) = workspace.focus_panel::<ServerPanel>(window, cx) {
            panel.read(cx).search.focus_handle(cx).focus(window, cx);
        }
    });
    workspace.register_action(|workspace, _: &NewGroup, window, cx| {
        if let Some(panel) = workspace.focus_panel::<ServerPanel>(window, cx) {
            groups::show(panel, None, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &NewServer, window, cx| {
        if let Some(panel) = workspace.focus_panel::<ServerPanel>(window, cx) {
            connection::show(panel, None, false, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &QuickConnect, window, cx| {
        if let Some(panel) = workspace.focus_panel::<ServerPanel>(window, cx) {
            connection::show(panel, None, true, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &ProjectDiagnostics, window, cx| {
        if let Some(panel) = workspace.panel::<ServerPanel>(cx) {
            window.defer(cx, move |window, cx| {
                ops::permissions::show_verified(panel, window, cx)
            });
        }
    });
    workspace.register_action(|workspace, _: &OpenTransfers, window, cx| {
        let queue = Registry::global(cx).read(cx).queue.clone();
        let owner = workspace.weak_handle();
        window.defer(cx, move |window, cx| Queue::open(queue, owner, window, cx));
    });
}

impl ServerPanel {
    fn host(&self, id: Uuid, cx: &App) -> Option<Host> {
        let catalog = &self.registry.read(cx).catalog;
        self.temporary
            .iter()
            .find(|h| h.id == id)
            .cloned()
            .or_else(|| {
                catalog
                    .hosts
                    .iter()
                    .find(|h| h.id == id)
                    .map(|h| catalog.resolved(h))
            })
    }
    fn lookup(&self, id: &str, cx: &App) -> Option<Host> {
        if let Some(link) = self.links.values().find(|link| link.endpoint.id() == id) {
            return self.host(link.host.id, cx);
        }
        self.temporary
            .iter()
            .chain(self.registry.read(cx).catalog.hosts.iter())
            .filter_map(|h| self.host(h.id, cx))
            .find(|h| h.session_id() == id)
    }
    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        self.local_bookmarks = self.registry.read(cx).catalog.local_bookmarks.clone();
        self.revalidate_diagnostics(cx);
        for link in self.links.values_mut() {
            if let Some(host) = self
                .registry
                .read(cx)
                .catalog
                .hosts
                .iter()
                .find(|h| h.id == link.host.id)
            {
                link.host.bookmarks = host.bookmarks.clone();
            }
        }
        let valid = |id: Uuid, revision: &str| {
            self.host(id, cx)
                .is_some_and(|h| h.session_id() == revision)
        };
        let retired: Vec<_> = self
            .links
            .iter()
            .filter(|(id, link)| !valid(**id, &link.configuration))
            .map(|(id, _)| *id)
            .chain(
                self.automation
                    .commands
                    .iter()
                    .filter(|(id, (configuration, _, _))| !valid(**id, configuration))
                    .map(|(id, _)| *id),
            )
            .chain(
                self.pending
                    .iter()
                    .filter(|(id, (key, _))| !valid(**id, key))
                    .map(|(id, _)| *id),
            )
            .chain(
                self.terminal_starts
                    .values()
                    .filter(|start| !valid(start.host, &start.key))
                    .map(|start| start.host),
            )
            .chain(
                self.tunnels
                    .iter()
                    .filter(|(id, tunnel)| !valid(**id, &tunnel.key))
                    .map(|(id, _)| *id),
            )
            .chain(self.terminals.iter().filter_map(|(id, shell)| {
                shell
                    .upgrade()
                    .filter(|s| !valid(*id, &s.read(cx).key))
                    .map(|_| *id)
            }))
            .collect();
        for id in retired {
            self.disconnect(id, cx)
        }
        cx.notify();
    }
    fn change(&mut self, change: impl FnOnce(&mut Catalog), cx: &mut Context<Self>) -> bool {
        match self
            .registry
            .update(cx, |registry, cx| registry.change(change, cx))
        {
            Ok(()) => true,
            Err(error) => {
                self.failed(&error.to_string(), cx);
                false
            }
        }
    }
    fn failed(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.status = Some((t(reason).to_owned(), Color::Error));
        cx.notify();
    }
    fn success(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.status = Some((reason.into(), Color::Success));
        cx.notify();
    }
    fn disconnect(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.mark_disconnected(id);
        self.automation.disconnect(id);
        self.cancel_terminal_start(id, cx);
        self.pending.remove(&id);
        self.revoke_agent(id, cx);
        self.tunnels.remove(&id);
        if let Some(link) = self.links.remove(&id) {
            link.endpoint.close();
        }
        self.terminals.retain(|(key, view)| {
            let Some(view) = view.upgrade() else {
                return false;
            };
            if *key == id {
                view.update(cx, |view, cx| view.disconnect(cx));
                false
            } else {
                true
            }
        });
        self.success(t("Disconnected"), cx);
    }
    fn confirm_disconnect(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host(id, cx) else {
            return;
        };
        let active = self
            .links
            .get(&id)
            .is_some_and(|link| self.queue.read(cx).active_for(link.endpoint.id()));
        let detail = format!(
            "{}\n{}\n{}\n{}",
            host.target(),
            self.disconnect_summary(id, cx),
            t("This closes the server’s terminals, file connection, tunnels and Agent access."),
            if active {
                t("Active transfers will stop. Check partial files before resuming.")
            } else {
                ""
            }
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Disconnect server?"),
            Some(&detail),
            &[t("Cancel"), t("Disconnect")],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(1) {
                this.update(cx, |this, cx| this.disconnect(id, cx))
                    .log_err();
            }
        })
        .detach();
    }
    fn endpoints(&self) -> Vec<Endpoint> {
        self.links
            .values()
            .filter(|link| link.endpoint.active())
            .map(|link| link.endpoint.clone())
            .collect()
    }
    fn initial_local(&self, cx: &App) -> PathBuf {
        self.workspace
            .upgrade()
            .and_then(|w| {
                let project = w.read(cx).project().read(cx);
                if !project.is_local() {
                    return None;
                }
                project
                    .visible_worktrees(cx)
                    .find(|tree| !tree.read(cx).is_single_file())
                    .map(|tree| tree.read(cx).abs_path().to_path_buf())
            })
            .unwrap_or_else(|| Endpoint::local().home().to_owned())
    }
    fn bookmarks(&self, id: &str) -> Vec<PathBuf> {
        if id == "local" {
            return self.local_bookmarks.clone();
        }
        self.links
            .values()
            .find(|l| l.endpoint.id() == id)
            .map(|l| l.host.bookmarks.clone())
            .unwrap_or_default()
    }
    fn toggle_bookmark(&mut self, id: &str, path: PathBuf, cx: &mut Context<Self>) {
        if id == "local" {
            self.change(
                |catalog| {
                    if catalog.local_bookmarks.contains(&path) {
                        catalog.local_bookmarks.retain(|p| p != &path)
                    } else {
                        catalog.local_bookmarks.push(path)
                    }
                },
                cx,
            );
            return;
        }
        let Some(host) = self.lookup(id, cx) else {
            return;
        };
        if path.to_str().is_none() {
            self.failed("Unsupported file name.", cx);
            return;
        }
        let mut bookmarks = host.bookmarks.clone();
        if bookmarks.contains(&path) {
            bookmarks.retain(|p| *p != path)
        } else {
            bookmarks.push(path)
        }
        if let Some(temp) = self.temporary.iter_mut().find(|h| h.id == host.id) {
            temp.bookmarks = bookmarks.clone();
        } else if !self.change(
            |cat| {
                if let Some(h) = cat.hosts.iter_mut().find(|h| h.id == host.id) {
                    h.bookmarks = bookmarks.clone()
                }
            },
            cx,
        ) {
            return;
        }
        if let Some(link) = self.links.get_mut(&host.id) {
            link.host.bookmarks = bookmarks;
        }
        cx.notify()
    }
    fn reconnect(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(host) = self.lookup(id, cx) {
            self.connect(host, false, window, cx)
        } else {
            self.failed("Server settings changed. Open a new connection.", cx)
        }
    }
    fn open_terminal_for(
        &mut self,
        id: &str,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = self.lookup(id, cx) {
            self.terminal(host, path, false, window, cx)
        } else {
            self.failed("Server settings changed. Open a new connection.", cx)
        }
    }
    fn open_project_for(
        &mut self,
        id: &str,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = self.lookup(id, cx) {
            self.open_project(host, path, window, cx)
        } else {
            self.failed("Server settings changed. Open a new connection.", cx)
        }
    }
}

impl EventEmitter<PanelEvent> for ServerPanel {}
impl Focusable for ServerPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Panel for ServerPanel {
    fn persistent_name() -> &'static str {
        "ServerPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        if self.registry.read(cx).right {
            DockPosition::Right
        } else {
            DockPosition::Left
        }
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let right = position == DockPosition::Right;
        self.registry.update(cx, |registry, cx| {
            registry.right = right;
            cx.notify()
        });
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_, _| {
            store
                .write_kvp("luma.servers.right".into(), right.to_string())
                .await
        })
        .detach_and_log_err(cx);
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(302.)
    }
    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(230.))
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(t("Servers"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        9
    }
}
