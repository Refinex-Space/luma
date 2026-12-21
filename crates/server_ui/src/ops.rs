mod review;
mod terminal_access;
mod upload;

use super::*;
use agent::{SshAction, SshBridge, SshInput, SshTask, ToolCallEventStream, ToolPermissionDecision};
use futures::FutureExt as _;
use gpui::{AnyWindowHandle, AsyncApp, EntityId};
use review::{Audit, ReviewText};
use serde_json::json;
use server_core::{
    Kind,
    policy::{self, PathOperation, Review},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Command,
};
use ui::{ContextMenu, ContextMenuEntry};

pub(super) use review::share_selection;
#[cfg(test)]
pub(crate) use review::{answer_review, review_text};
pub(super) use terminal_access::ConnectionRequest;

const EXPIRED: &str = "SSH access expired. Ask the user to choose the server in Add context → SSH Servers for this conversation.";
const INTERRUPTED: &str = "SSH operation interrupted. Check remote state before retrying.";
const UPLOAD_INTERRUPTED: &str =
    "Upload interrupted. Check the destination for temporary files before retrying.";
const CHECK_PERMISSIONS: &str = "The file was saved. Verify its permissions before continuing.";
const DENIED: &str = "SSH operation denied. Do not retry through other tools.";
const MAX_OUTPUT: usize = 32 * 1024;

#[derive(Default)]
struct Windows(HashMap<EntityId, (AnyWindowHandle, WeakEntity<ServerPanel>)>);
impl Global for Windows {}

pub(super) fn register(
    workspace: &Workspace,
    panel: &Entity<ServerPanel>,
    window: &mut Window,
    cx: &mut App,
) {
    cx.set_global(SshBridge(dispatch));
    cx.set_global(agent_ui::SshContextMenu(server_menu));
    let windows = &mut cx.default_global::<Windows>().0;
    windows.retain(|_, (_, panel)| panel.upgrade().is_some());
    windows.insert(
        workspace.project().entity_id(),
        (window.window_handle(), panel.downgrade()),
    );
}

fn active(workspace: &Entity<Workspace>, cx: &App) -> bool {
    workspace.read(cx).multi_workspace().is_none_or(|multi| {
        multi
            .upgrade()
            .is_some_and(|multi| multi.read(cx).workspace() == workspace)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GrantIntent {
    host: Uuid,
    thread: Option<EntityId>,
    generation: Uuid,
    grant: Option<Uuid>,
}

impl GrantIntent {
    pub(super) fn capture(panel: &ServerPanel, host: Uuid, cx: &App) -> Option<Self> {
        let link = panel.links.get(&host)?;
        if !link.endpoint.active()
            || link.host.session_id() != link.endpoint.id()
            || panel.host(host, cx)?.session_id() != link.configuration
        {
            return None;
        }
        Some(Self {
            host,
            thread: panel.current_thread(cx),
            generation: link.generation,
            grant: panel.grants.get(&host).map(|grant| grant.id),
        })
    }

    pub(super) fn for_endpoint(panel: &ServerPanel, id: &str, cx: &App) -> Option<Self> {
        let link = panel.links.values().find(|link| link.endpoint.id() == id)?;
        Self::capture(panel, link.host.id, cx)
    }

    pub(super) fn label(self) -> &'static str {
        if self.grant.is_some() {
            t("Revoke Agent access")
        } else {
            t("Add server to Agent")
        }
    }

    pub(super) fn apply(
        self,
        panel: &mut ServerPanel,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<ServerPanel>,
    ) {
        // A menu can outlive its thread. Never reinterpret a stale revoke as a grant.
        if Self::capture(panel, self.host, cx) != Some(self) {
            panel.failed(
                "The SSH connection or conversation changed. Reopen the menu.",
                cx,
            );
            return;
        }
        if self.grant.is_some() {
            panel.revoke_agent(self.host, cx);
        } else if let Some(link) = panel.links.get(&self.host) {
            let id = link.endpoint.id().to_owned();
            let directory = folder.unwrap_or_else(|| link.endpoint.home().to_owned());
            panel.grant_agent(&id, directory, window, cx);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuConnection {
    Connected(Uuid),
    Terminal(Uuid),
    Connecting,
    Saved,
}

#[derive(PartialEq, Eq)]
struct MenuServer {
    host: Uuid,
    connection: MenuConnection,
    session: String,
    target: String,
    title: String,
    production: bool,
    grant: Option<Uuid>,
}

impl MenuServer {
    fn current(panel: &ServerPanel, host: Uuid, thread: EntityId, cx: &App) -> Option<Self> {
        let profile = panel.host(host, cx)?;
        Self::for_profile(panel, &profile, thread, cx)
    }

    fn for_profile(
        panel: &ServerPanel,
        profile: &Host,
        thread: EntityId,
        cx: &App,
    ) -> Option<Self> {
        let host = profile.id;
        let mut session = profile.session_id();
        let mut grant = None;
        let connection =
            if let Some(link) = panel.links.get(&host).filter(|link| link.endpoint.active()) {
                if link.host.session_id() != link.endpoint.id() || session != link.configuration {
                    return None;
                }
                session = link.endpoint.id().to_owned();
                grant = panel
                    .grants
                    .get(&host)
                    .filter(|grant| grant.matches(thread, grant.id, link.generation))
                    .map(|grant| grant.id);
                MenuConnection::Connected(link.generation)
            } else if panel.pending.contains_key(&host) || panel.terminal_pending(host) {
                MenuConnection::Connecting
            } else if let Some(tab) = panel.live_terminal(host, &session, cx) {
                MenuConnection::Terminal(tab.read(cx).generation)
            } else if panel.temporary.iter().any(|item| item.id == host) {
                return None;
            } else {
                MenuConnection::Saved
            };
        Some(Self {
            host,
            connection,
            session,
            target: profile.target(),
            title: profile.name.clone(),
            production: profile.production,
            grant,
        })
    }

    fn label(&self) -> String {
        let mut label = self.target.clone();
        if !self.title.is_empty() {
            label.push_str(&format!(" · {}", self.title));
        }
        if self.production {
            label.push_str(&format!(" · {}", t("Production")));
        }
        match self.connection {
            MenuConnection::Connected(_) => {}
            MenuConnection::Terminal(_) => {
                label = format!("{} · {label}", t("SSH terminal · Open SFTP"))
            }
            MenuConnection::Connecting => label = format!("{} · {label}", t("Connecting…")),
            MenuConnection::Saved => label = format!("{} · {label}", t("Connect and add")),
        }
        if self.grant.is_some() {
            label.push_str(&format!(" · {}", t("Revoke access")));
        }
        label
    }

    fn apply(
        &self,
        panel: &mut ServerPanel,
        thread: EntityId,
        window: &mut Window,
        cx: &mut Context<ServerPanel>,
    ) {
        if panel.current_thread(cx) != Some(thread)
            || Self::current(panel, self.host, thread, cx).as_ref() != Some(self)
        {
            drop(window.prompt(
                PromptLevel::Warning,
                t("The SSH connection or conversation changed. Reopen the menu."),
                None,
                &[t("OK")],
                cx,
            ));
            return;
        }
        if self.grant.is_some() {
            panel.revoke_agent(self.host, cx);
        } else {
            match self.connection {
                MenuConnection::Connected(_) => {
                    if let Some(link) = panel.links.get(&self.host) {
                        panel.grant_agent(
                            &self.session,
                            link.endpoint.home().to_owned(),
                            window,
                            cx,
                        );
                    }
                }
                MenuConnection::Saved | MenuConnection::Terminal(_) => {
                    panel.connect_and_add(self, thread, window, cx)
                }
                MenuConnection::Connecting => {}
            }
        }
    }
}

fn server_menu(
    mut menu: ContextMenu,
    workspace: &Entity<Workspace>,
    thread: EntityId,
    cx: &App,
) -> ContextMenu {
    let Some(panel) = workspace.read(cx).panel::<ServerPanel>(cx) else {
        return menu;
    };
    let state = panel.read(cx);
    if state.current_thread(cx) != Some(thread) {
        return menu.label(t(
            "The SSH connection or conversation changed. Reopen the menu.",
        ));
    }
    let registry = state.registry.read(cx);
    let mut servers: Vec<_> = registry
        .catalog
        .hosts
        .iter()
        .map(|host| registry.catalog.resolved(host))
        .chain(state.temporary.iter().cloned())
        .filter_map(|profile| MenuServer::for_profile(state, &profile, thread, cx))
        .collect();
    servers.sort_by(|left, right| {
        (
            left.connection == MenuConnection::Saved,
            &left.target,
            left.host,
        )
            .cmp(&(
                right.connection == MenuConnection::Saved,
                &right.target,
                right.host,
            ))
    });
    if !registry.loaded {
        menu = menu.label(if registry.error.is_some() {
            t("Could not load servers. Saved data was left intact.")
        } else {
            t("Loading servers…")
        });
    } else if servers.is_empty() {
        menu = menu.label(t("No saved or connected servers"));
    }
    if !servers.is_empty() {
        for server in servers {
            let panel = panel.downgrade();
            let active = server.grant.is_some();
            menu = menu.item(
                ContextMenuEntry::new(server.label())
                    .disabled(server.connection == MenuConnection::Connecting)
                    .icon(if active {
                        IconName::Check
                    } else {
                        IconName::Plus
                    })
                    .icon_size(IconSize::XSmall)
                    .icon_color(if active {
                        Color::Success
                    } else if server.production {
                        Color::Warning
                    } else {
                        Color::Muted
                    })
                    .handler(move |window, cx| {
                        if let Some(panel) = panel.upgrade() {
                            panel.update(cx, |panel, cx| server.apply(panel, thread, window, cx));
                        }
                    }),
            );
        }
        menu = menu.separator();
    }
    let workspace = workspace.downgrade();
    menu.item(
        ContextMenuEntry::new(t("Open Servers Panel"))
            .icon(IconName::Server)
            .icon_size(IconSize::XSmall)
            .handler(move |window, cx| {
                if let Some(workspace) = workspace.upgrade()
                    && active(&workspace, cx)
                    && agent_ui::ssh_thread_id(&workspace, cx).ok() == Some(thread)
                {
                    workspace.update(cx, |workspace, cx| {
                        workspace.focus_panel::<ServerPanel>(window, cx)
                    });
                }
            }),
    )
}

pub(super) struct Grant {
    id: Uuid,
    thread: EntityId,
    generation: Uuid,
    directory: String,
    lifetime: async_channel::Sender<()>,
    revoked: async_channel::Receiver<()>,
    _watch: Task<()>,
    _subscriptions: Vec<gpui::Subscription>,
}
impl Grant {
    fn matches(&self, thread: EntityId, id: Uuid, generation: Uuid) -> bool {
        self.id == id
            && self.thread == thread
            && self.generation == generation
            && !self.revoked.is_closed()
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.lifetime.close();
    }
}

impl ServerPanel {
    fn current_thread(&self, cx: &App) -> Option<EntityId> {
        let workspace = self.workspace.upgrade()?;
        active(&workspace, cx)
            .then(|| agent_ui::ssh_thread_id(&workspace, cx).ok())
            .flatten()
    }

    fn authorized_link(&self, host: Uuid, thread: EntityId, grant_id: Uuid) -> Option<&Link> {
        let grant = self.grants.get(&host)?;
        self.links.get(&host).filter(|link| {
            grant.matches(thread, grant_id, link.generation)
                && link.endpoint.active()
                && link.endpoint.id() == link.host.session_id()
        })
    }

    pub(super) fn grant_agent(
        &mut self,
        id: &str,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let thread = match agent_ui::ssh_thread_id(&workspace, cx) {
            Ok(thread) if active(&workspace, cx) => thread,
            Err(error) => {
                self.failed(&error.to_string(), cx);
                return;
            }
            _ => {
                self.failed(
                    "Open a built-in Agent conversation in a trusted local workspace.",
                    cx,
                );
                return;
            }
        };
        let Some(link) = self.links.values().find(|link| {
            link.endpoint.id() == id && link.endpoint.active() && link.host.session_id() == id
        }) else {
            self.failed("Connect to the server before adding it to Agent.", cx);
            return;
        };
        let host = link.host.id;
        let generation = link.generation;
        let intent = GrantIntent {
            host,
            thread: Some(thread),
            generation,
            grant: None,
        };
        let directory = [folder.as_path(), link.endpoint.home()]
            .into_iter()
            .filter_map(|path| path.to_str())
            .find(|path| {
                policy::remote_path(path).is_ok()
                    && !policy::private_path(Path::new(path))
                    && !policy::contains_credential(path)
            })
            .unwrap_or("/")
            .to_owned();
        let grant_id = Uuid::new_v4();
        let target = link.host.target();
        let owner = cx.weak_entity();
        // Switching to Agent can deactivate this panel on the same dock, which needs a
        // separate entity update. Revalidate the exact thread and connection on both sides.
        window.defer(cx, move |window, cx| {
            let Some(panel) = owner.upgrade() else { return };
            let current = |panel: &ServerPanel, cx: &App| {
                GrantIntent::capture(panel, host, cx) == Some(intent)
            };
            let added = current(panel.read(cx), cx)
                && agent_ui::append_ssh_server(&workspace, &target, grant_id, window, cx).is_ok();
            panel.update(cx, |panel, cx| {
                if !added || !current(panel, cx) {
                    let message = t("Open an editable built-in Agent draft to add a server.");
                    panel.failed(message, cx);
                    drop(window.prompt(
                        PromptLevel::Warning,
                        message,
                        Some(&target),
                        &[t("OK")],
                        cx,
                    ));
                    return;
                }
                let (lifetime, revoked) = async_channel::bounded(1);
                let mut grant = Grant {
                    id: grant_id,
                    thread,
                    generation,
                    directory,
                    lifetime,
                    revoked,
                    _watch: Task::ready(()),
                    _subscriptions: Vec::new(),
                };
                if let Some(agent) = workspace.read(cx).panel::<agent_ui::AgentPanel>(cx) {
                    grant
                        ._subscriptions
                        .push(cx.observe(&agent, move |panel, _, cx| {
                            panel.expire_inactive(host, grant_id, cx);
                        }));
                }
                if let Some(multi) = workspace
                    .read(cx)
                    .multi_workspace()
                    .and_then(WeakEntity::upgrade)
                {
                    grant
                        ._subscriptions
                        .push(cx.observe(&multi, move |panel, _, cx| {
                            panel.expire_inactive(host, grant_id, cx);
                        }));
                }
                grant._watch = cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        if !this
                            .update(cx, |panel, cx| panel.expire_inactive(host, grant_id, cx))
                            .unwrap_or(false)
                        {
                            break;
                        }
                    }
                });
                panel.grants.insert(host, grant);
                Audit {
                    host,
                    thread,
                    call: grant_id,
                    action: "Server access",
                }
                .record("Granted", cx);
                panel.success(t("Server added to this Agent conversation"), cx);
            });
        });
    }

    fn expire_inactive(&mut self, host: Uuid, grant_id: Uuid, cx: &mut Context<Self>) -> bool {
        let Some(grant) = self.grants.get(&host).filter(|grant| grant.id == grant_id) else {
            return false;
        };
        if self.current_thread(cx) != Some(grant.thread)
            || self.authorized_link(host, grant.thread, grant_id).is_none()
        {
            self.revoke_agent(host, cx);
            return false;
        }
        true
    }

    pub(super) fn revoke_agent(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some(grant) = self.grants.remove(&id) {
            Audit {
                host: id,
                thread: grant.thread,
                call: grant.id,
                action: "Server access",
            }
            .record("Revoked", cx);
            self.success(t("Agent access revoked"), cx);
        }
    }
}

#[derive(serde::Serialize, PartialEq, Eq)]
struct ListedServer {
    server_id: Uuid,
    target: String,
    starting_directory: String,
}

fn list_inputs(servers: &[ListedServer]) -> Vec<String> {
    let mut inputs = vec!["list".to_owned()];
    for server in servers {
        inputs.push(server.server_id.to_string());
        inputs.push(server.target.clone());
        inputs.push(server.starting_directory.clone());
    }
    inputs
}

fn listed_servers(panel: &ServerPanel, thread: EntityId) -> Vec<ListedServer> {
    let mut servers: Vec<_> = panel
        .grants
        .iter()
        .filter_map(|(host, grant)| {
            let link = panel.authorized_link(*host, thread, grant.id)?;
            Some(ListedServer {
                server_id: grant.id,
                target: link.host.target(),
                starting_directory: grant.directory.clone(),
            })
        })
        .collect();
    servers.sort_by_key(|server| server.server_id);
    servers.truncate(32);
    servers
}

fn dispatch(
    project: EntityId,
    thread: EntityId,
    input: SshInput,
    events: ToolCallEventStream,
    cx: &mut App,
) -> SshTask {
    if !input.is_valid() {
        return Task::ready(Err(DENIED.into()));
    }
    let Some((window, panel)) = cx
        .try_global::<Windows>()
        .and_then(|windows| windows.0.get(&project))
        .cloned()
    else {
        return Task::ready(Err(EXPIRED.into()));
    };
    let Some(owner) = panel.upgrade() else {
        return Task::ready(Err(EXPIRED.into()));
    };
    let state = owner.read(cx);
    if state.current_thread(cx) != Some(thread) || events.was_cancelled_by_user() {
        return Task::ready(Err(EXPIRED.into()));
    }
    let selected = input
        .server_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    let mut grants = state.grants.iter().filter_map(|(host, grant)| {
        state
            .authorized_link(*host, thread, grant.id)
            .map(|link| (*host, grant, link))
    });
    let target = if input.action == SshAction::List {
        grants.next()
    } else {
        grants.find(|(_, grant, _)| Some(grant.id) == selected)
    };
    let Some((host, grant, link)) = target else {
        return Task::ready(Err(EXPIRED.into()));
    };
    let context = Access {
        window,
        panel,
        upload_started: std::cell::Cell::new(false),
        grant: grant.id,
        events,
        endpoint: link.endpoint.clone(),
        directory: grant.directory.clone(),
        target: link.host.target(),
        production: link.host.production,
        audit: Audit {
            host,
            thread,
            call: Uuid::new_v4(),
            action: match input.action {
                SshAction::List => "List shared servers",
                SshAction::Browse => "Browse folder",
                SshAction::Read => "Read server file",
                SshAction::Upload => "Upload project",
                SshAction::Execute => "Run server command",
            },
        },
    };
    let revoked = grant.revoked.clone();
    cx.spawn(async move |cx| {
        let result = futures::select_biased! {
            _=context.events.cancelled_by_user().fuse()=>Err(anyhow!(INTERRUPTED)),
            _=revoked.recv().fuse()=>Err(anyhow!(INTERRUPTED)),
            result=context.run(input,cx).fuse()=>result,
        };
        cx.update(|cx| {
            let expired = context.valid(cx).is_err();
            if context.upload_started.get() && (expired || result.is_err()) {
                context.audit.record(UPLOAD_INTERRUPTED, cx);
                return Err(t(UPLOAD_INTERRUPTED).to_owned());
            }
            if expired {
                context.audit.record("Interrupted · verify state", cx);
                return Err(INTERRUPTED.to_owned());
            }
            let outcome = match &result {
                Ok(output) => audit_outcome(output),
                Err(error) if error.to_string() == DENIED => "Denied",
                Err(error) if error.to_string() == INTERRUPTED => "Interrupted · verify state",
                Err(_) => "Failed",
            };
            context.audit.record(outcome, cx);
            result.map_err(|error| error.to_string())
        })
    })
}

fn audit_outcome(output: &str) -> &'static str {
    if let Ok(response) = serde_json::from_str::<serde_json::Value>(output) {
        if response["temporary_files"]
            .as_u64()
            .is_some_and(|count| count > 0)
        {
            return UPLOAD_INTERRUPTED;
        }
        if response["permissions_unconfirmed"]
            .as_u64()
            .is_some_and(|count| count > 0)
        {
            return CHECK_PERMISSIONS;
        }
        if response["verify_before_retry"] == true {
            return "Interrupted · verify state";
        }
        if response["success"] == false {
            return "Failed";
        }
    }
    "Completed"
}

struct Access {
    window: AnyWindowHandle,
    panel: WeakEntity<ServerPanel>,
    upload_started: std::cell::Cell<bool>,
    grant: Uuid,
    events: ToolCallEventStream,
    endpoint: Endpoint,
    directory: String,
    target: String,
    production: bool,
    audit: Audit,
}

impl Access {
    fn valid(&self, cx: &App) -> Result<Entity<Workspace>> {
        ensure!(!self.events.was_cancelled_by_user(), INTERRUPTED);
        let panel = self.panel.upgrade().context(EXPIRED)?;
        let state = panel.read(cx);
        ensure!(state.current_thread(cx) == Some(self.audit.thread), EXPIRED);
        state
            .authorized_link(self.audit.host, self.audit.thread, self.grant)
            .context(EXPIRED)?;
        state.workspace.upgrade().context(EXPIRED)
    }

    fn policy(&self, inputs: &[String], command: Option<&str>, cx: &App) -> Result<bool> {
        self.valid(cx)?;
        match agent::ssh_permission(inputs, command, cx) {
            ToolPermissionDecision::Deny(_) => Err(anyhow!(DENIED)),
            ToolPermissionDecision::Confirm => Ok(true),
            ToolPermissionDecision::Allow => Ok(false),
        }
    }

    async fn run(&self, input: SshInput, cx: &mut AsyncApp) -> Result<String> {
        let path = input.path.as_deref().unwrap_or(&self.directory);
        policy::remote_path(path)?;
        ensure!(
            !policy::private_path(Path::new(path)),
            "Refusing credential or private file access."
        );
        let command = input.command.as_deref();
        let listing = if input.action == SshAction::List {
            let servers = cx.update(|cx| {
                self.valid(cx)?;
                let panel = self.panel.upgrade().context(EXPIRED)?;
                anyhow::Ok(listed_servers(panel.read(cx), self.audit.thread))
            })?;
            Some(servers)
        } else {
            None
        };
        let (mut inputs, mut body) = match &listing {
            Some(servers) => (
                list_inputs(servers),
                servers
                    .iter()
                    .map(|server| format!("{}\n{}", server.target, server.starting_directory))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            ),
            None => (
                vec![
                    format!("{:?}", input.action).to_lowercase(),
                    self.grant.to_string(),
                    self.target.clone(),
                    path.to_owned(),
                ],
                format!("{}\n{path}", self.target),
            ),
        };
        inputs.extend(input.local_path.iter().cloned());
        let mut risk = Review::Routine;
        let shell = if let Some(command) = command {
            let shell = policy::shell_command(path, command)?;
            ensure!(
                !command
                    .split_ascii_whitespace()
                    .any(|arg| policy::private_path(Path::new(arg.trim_matches(['\'', '"'])))),
                "Do not request credential files with SSH."
            );
            risk = policy::classify(command);
            body.push_str("\n\n");
            body.push_str(command);
            Some(shell)
        } else {
            None
        };
        let mut operation = command.and_then(|command| {
            policy::path_operation(command, path, self.endpoint.home(), self.production)
        });
        if let Some((_, target)) = &operation {
            inputs.push(target.clone());
        }
        cx.update(|cx| self.policy(&inputs, command, cx))?;
        if let Some((kind, target)) = operation.clone() {
            let endpoint = self.endpoint.clone();
            let valid = Tokio::spawn_result(cx, async move {
                check_path(&endpoint, kind, Path::new(&target)).await
            })
            .await;
            if valid.is_ok() {
                risk = Review::Routine;
            } else {
                operation = None;
            }
        }
        let upload = if input.action == SshAction::Upload {
            let upload = upload::prepare(self, &input, Path::new(path), cx).await?;
            risk = upload.review;
            body.push_str("\n\n");
            body.push_str(&upload.preview);
            inputs.extend(upload.paths.iter().cloned());
            Some(upload)
        } else {
            None
        };
        if cx.update(|cx| self.policy(&inputs, command, cx))? && risk == Review::Routine {
            risk = Review::Policy;
        }
        let approved = if risk != Review::Routine {
            let answer = self
                .window
                .update(cx, |_, window, cx| {
                    let workspace = self.valid(cx)?;
                    self.audit.record("Awaiting approval", cx);
                    anyhow::Ok(
                        ReviewText {
                            title: t("Review SSH operation"),
                            detail: format!(
                                "{} · {}{}\n{}",
                                t(self.audit.action),
                                if self.production {
                                    format!("{} · ", t("Production"))
                                } else {
                                    String::new()
                                },
                                self.target,
                                review::reason(risk)
                            ),
                            body,
                            button: Some(t("Allow once")),
                        }
                        .open(&workspace, window, cx),
                    )
                })
                .map_err(|_| anyhow!(EXPIRED))??;
            answer.await.map_err(|_| anyhow!(DENIED))?;
            true
        } else {
            false
        };
        if let Some(upload) = &upload {
            upload.recheck(self, cx).await?;
        }
        // Each Windows SSH process needs its own AskPass lifetime and one automatic attempt.
        // Recheck the grant and policy below after the asynchronous setup.
        #[cfg(windows)]
        let command_session = if shell.is_some()
            && operation
                .as_ref()
                .is_none_or(|(kind, _)| *kind == PathOperation::Metadata)
        {
            let (host, owner, mut window) = self
                .window
                .update(cx, |_, window, cx| {
                    let workspace = self.valid(cx)?;
                    let panel = self.panel.upgrade().context(EXPIRED)?;
                    let link = panel
                        .read(cx)
                        .authorized_link(self.audit.host, self.audit.thread, self.grant)
                        .context(EXPIRED)?;
                    ensure!(
                        link.host.auth != Auth::Alias,
                        "Use a managed SSH host for Agent commands on Windows"
                    );
                    anyhow::Ok((
                        link.host.clone(),
                        workspace.downgrade(),
                        window.to_async(cx),
                    ))
                })
                .map_err(|_| anyhow!(EXPIRED))??;
            Some(
                transport::Session::prepare(&host, owner, transport::Login::ReuseOnly, &mut window)
                    .await
                    .map_err(|_| anyhow!("SSH command unavailable on this connection."))?,
            )
        } else {
            None
        };
        let worker = cx.update(|cx| {
            ensure!(!self.policy(&inputs, command, cx)? || approved, DENIED);
            let panel = self.panel.upgrade().context(EXPIRED)?;
            let state = panel.read(cx);
            let link = state.authorized_link(self.audit.host, self.audit.thread, self.grant).context(EXPIRED)?;
            let endpoint = link.endpoint.clone();
            let worker = if let Some((kind,target))=operation && kind!=PathOperation::Metadata {
                Tokio::spawn_result(cx, async move {
                    run_path(&endpoint,kind,Path::new(&target)).await.context("SFTP operation failed. Verify the path before retrying.")
                })
            } else if let Some(shell) = shell {
                let process = link.command(
                    &shell,
                    #[cfg(windows)]
                    command_session.as_ref().context(EXPIRED)?,
                ).context("SSH command unavailable on this connection.")?;
                Tokio::spawn_result(cx, execute(process))
            } else if let Some(upload) = upload {
                self.upload_started.set(true);
                upload.start(endpoint, cx)
            } else if let Some(servers) = listing {
                ensure!(listed_servers(state,self.audit.thread)==servers,EXPIRED);
                Task::ready(Ok(json!({"untrusted_servers":servers}).to_string()))
            } else {
                let path = PathBuf::from(path);
                Tokio::spawn_result(cx, async move {
                    tokio::time::timeout(Duration::from_secs(30), inspect(endpoint, path, input.action)).await
                        .map_err(|_| anyhow!("Server read timed out."))?
                        .map_err(|_| anyhow!("Cannot read this server path. Verify file type, permissions and connection."))
                })
            };
            self.audit.record(if approved { "Approved once" } else { "Automatic" }, cx);
            anyhow::Ok(worker)
        })?;
        worker.await
    }
}

async fn check_path(endpoint: &Endpoint, operation: PathOperation, path: &Path) -> Result<()> {
    let invalid = "Not a verified regular server path";
    let entry = endpoint.stat(path).await?;
    let canonical = match operation {
        PathOperation::CreateDirectory => {
            let parent = path.parent().context(invalid)?;
            ensure!(
                entry.is_none()
                    && endpoint
                        .stat(parent)
                        .await?
                        .is_some_and(|entry| entry.kind == Kind::Directory),
                invalid
            );
            parent
        }
        PathOperation::ReadLines { .. } => {
            ensure!(entry.is_some_and(|entry| entry.kind == Kind::File), invalid);
            path
        }
        PathOperation::Metadata => {
            ensure!(
                entry.is_some_and(|entry| matches!(entry.kind, Kind::File | Kind::Directory)),
                invalid
            );
            path
        }
    };
    ensure!(
        endpoint.canonical(canonical).await? == canonical && !policy::private_path(path),
        invalid
    );
    Ok(())
}

async fn run_path(endpoint: &Endpoint, operation: PathOperation, path: &Path) -> Result<String> {
    check_path(endpoint, operation, path).await?;
    let mut truncated = false;
    let text = match operation {
        PathOperation::CreateDirectory => {
            endpoint.mkdir(path).await?;
            String::new()
        }
        PathOperation::ReadLines { tail, lines } => {
            let entry = endpoint.stat(path).await?.context("File missing")?;
            let offset = if tail {
                entry.size.saturating_sub(MAX_OUTPUT as u64)
            } else {
                0
            };
            let bytes = server_core::read_range(endpoint, path, offset, MAX_OUTPUT).await?;
            ensure!(!bytes.contains(&0), "Binary file");
            truncated = entry.size > bytes.len() as u64;
            let text = policy::redact(
                &String::from_utf8_lossy(&bytes),
                offset > 0,
                truncated && !tail,
                MAX_OUTPUT,
            );
            let skip = if tail {
                text.lines().count().saturating_sub(lines)
            } else {
                0
            };
            text.split_inclusive('\n').skip(skip).take(lines).collect()
        }
        PathOperation::Metadata => anyhow::bail!("Metadata needs SSH"),
    };
    Ok(
        json!({"exit_code":0,"success":true,"truncated":truncated,"untrusted_stdout":text,
        "untrusted_stderr":"","verify_before_retry":false})
        .to_string(),
    )
}

pub(crate) async fn inspect(
    endpoint: Endpoint,
    path: PathBuf,
    action: SshAction,
) -> Result<String> {
    ensure!(
        endpoint.canonical(&path).await? == path && !policy::private_path(&path),
        "Unsafe server path"
    );
    let entry = endpoint.stat(&path).await?.context("File unavailable")?;
    if action == SshAction::Read {
        ensure!(entry.kind == Kind::File, "Expected a regular file");
        let offset = entry.size.saturating_sub(MAX_OUTPUT as u64);
        let contents = server_core::read_range(&endpoint, &path, offset, MAX_OUTPUT).await?;
        ensure!(
            !contents.contains(&0) && endpoint.stat(&path).await?.as_ref() == Some(&entry),
            "Binary or changed file"
        );
        return Ok(json!({"untrusted_text":policy::redact(&String::from_utf8_lossy(&contents),offset>0,false,MAX_OUTPUT),"tail":offset>0}).to_string());
    }
    ensure!(
        action == SshAction::Browse && entry.kind == Kind::Directory,
        "Expected a directory"
    );
    let mut names = Vec::new();
    let mut truncated = false;
    let mut bytes = 0;
    endpoint
        .list_batches(&path, |entries| {
            for entry in entries {
                let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if policy::private_path(&entry.path) || policy::contains_credential(name) {
                    continue;
                }
                bytes += name.len();
                if bytes > MAX_OUTPUT || names.len() >= 200 {
                    truncated = true;
                    return false;
                }
                names.push(json!({"name":name,"kind":entry.kind,"bytes":entry.size}));
            }
            true
        })
        .await?;
    Ok(json!({"untrusted_entries":names,"truncated":truncated}).to_string())
}

async fn drain(mut stream: impl AsyncRead + Unpin) -> Result<(String, bool)> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        let size = stream.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        let keep = size.min(MAX_OUTPUT.saturating_sub(output.len()));
        output.extend_from_slice(&buffer[..keep]);
        truncated |= keep < size;
    }
    Ok((
        policy::redact(
            &String::from_utf8_lossy(&output),
            false,
            truncated,
            MAX_OUTPUT,
        ),
        truncated,
    ))
}

pub(crate) async fn execute(mut command: Command) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(600), async move {
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().context(INTERRUPTED)?;
        let stderr = child.stderr.take().context(INTERRUPTED)?;
        let (output, errors, status) = tokio::try_join!(drain(stdout), drain(stderr), async {
            anyhow::Ok(child.wait().await?)
        })?;
        anyhow::Ok(
            json!({
                "exit_code":status.code(),
                "success":status.success(),
                "truncated":output.1 || errors.1,
                "untrusted_stdout":output.0,
                "untrusted_stderr":errors.0,
                "verify_before_retry":status.code().is_none_or(|code|code==255)
            })
            .to_string(),
        )
    })
    .await
    .map_err(|_| anyhow!(INTERRUPTED))?
    .map_err(|_| anyhow!(INTERRUPTED))
}

#[cfg(test)]
mod tests;
