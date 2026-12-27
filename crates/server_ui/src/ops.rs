mod artifacts;
pub(crate) mod automation;
pub(crate) mod diagnostics;
mod jobs;
pub(super) mod permissions;
mod review;
mod terminal_access;
mod upload;

use super::*;
use agent_ui::resources::{self, Call, Group, Target};
use futures::FutureExt as _;
use gpui::{AnyWindowHandle, AsyncApp, EntityId};
use ide_ai::{SshAction, SshInput, ToolPermissionDecision};
use review::{Audit, ReviewText};
use serde_json::{Value, json};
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

pub(super) use review::{SelectionSource, share_selection};
#[cfg(test)]
pub(crate) use review::{answer_review, review_text};
pub(super) use terminal_access::ConnectionRequest;

const EXPIRED: &str = "revoked";
const INTERRUPTED: &str = "SSH operation interrupted. Check remote state before retrying.";
const UPLOAD_INTERRUPTED: &str =
    "Upload interrupted. Check the destination for temporary files before retrying.";
const CHECK_PERMISSIONS: &str = "The file was saved. Verify its permissions before continuing.";
const DENIED: &str = "denied";
const MAX_OUTPUT: usize = 32 * 1024;

pub(super) fn register(cx: &mut App) {
    cx.set_global(agent_ui::SshContextMenu(server_menu));
    resources::register_ssh_resolver(automation::resolve, cx);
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
        let thread = panel.current_thread(cx);
        Some(Self {
            host,
            thread,
            generation: link.generation,
            grant: thread.and_then(|thread| panel.grant_reference(host, thread, link.generation)),
        })
    }

    pub(super) fn for_endpoint(panel: &ServerPanel, id: &str, cx: &App) -> Option<Self> {
        let link = panel.links.values().find(|link| link.endpoint.id() == id)?;
        Self::capture(panel, link.host.id, cx)
    }

    pub(super) fn label(self) -> &'static str {
        if self.granted() {
            t("Revoke Agent access")
        } else {
            t("Add server to Agent")
        }
    }

    pub(super) fn granted(self) -> bool {
        self.grant.is_some()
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
        if let (Some(thread), Some(reference)) = (self.thread, self.grant) {
            panel.revoke_share(self.host, thread, reference, cx);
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
                grant = panel.grant_reference(host, thread, link.generation);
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
        if let Some(reference) = self.grant {
            panel.revoke_share(self.host, thread, reference, cx);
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
        let owner = panel.downgrade();
        if !registry.catalog.hosts.is_empty() {
            menu = menu.submenu(t("Project diagnostics"), move |mut menu, _, cx| {
                let Some(panel) = owner.upgrade() else {
                    return menu;
                };
                let state = panel.read(cx);
                let batch = panel.clone();
                menu = menu
                    .entry(t("Verified servers"), None, move |window, cx| {
                        let batch = batch.clone();
                        window.defer(cx, move |window, cx| {
                            permissions::show_verified(batch, window, cx)
                        });
                    })
                    .separator();
                let mut profiles = state
                    .registry
                    .read(cx)
                    .catalog
                    .hosts
                    .iter()
                    .collect::<Vec<_>>();
                profiles.sort_by_key(|host| (host.production, &host.group, &host.name));
                let mut production = false;
                for host in profiles {
                    if host.production && !production {
                        production = true;
                        menu = menu.separator().label(t("Production"));
                    }
                    let owner = owner.clone();
                    let id = host.id;
                    let enabled = state.diagnostics_enabled(id, cx);
                    let label = format!("{} · {} · {}", host.group, host.title(), host.target());
                    menu = menu.item(
                        ContextMenuEntry::new(label)
                            .icon(if enabled {
                                IconName::Check
                            } else {
                                IconName::Server
                            })
                            .icon_color(if host.production {
                                Color::Warning
                            } else {
                                Color::Muted
                            })
                            .handler(move |window, cx| {
                                if let Some(panel) = owner.upgrade()
                                    && panel.read(cx).current_thread(cx) == Some(thread)
                                {
                                    panel.update(cx, |state, cx| {
                                        state.configure_diagnostics(id, window, cx)
                                    });
                                }
                            }),
                    );
                }
                menu
            });
        }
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
    registration: resources::Grant,
    generation: Uuid,
    session: String,
    configuration: String,
    directory: String,
    recipient: String,
    _watch: Task<()>,
}

impl Grant {
    fn matches(&self, thread: EntityId, reference: Uuid, generation: Uuid) -> bool {
        self.registration.thread_id() == thread
            && self.registration.reference() == reference
            && self.generation == generation
            && self.registration.active()
    }
}

impl ServerPanel {
    fn current_thread(&self, cx: &App) -> Option<EntityId> {
        let workspace = self.workspace.upgrade()?;
        active(&workspace, cx)
            .then(|| agent_ui::ssh_thread_id(&workspace, cx).ok())
            .flatten()
    }

    fn selected_target(&self, cx: &App) -> Result<Target> {
        let workspace = self.workspace.upgrade().context(EXPIRED)?;
        ensure!(active(&workspace, cx), EXPIRED);
        agent_ui::resource_target(&workspace, cx)
    }

    fn grant_reference(&self, host: Uuid, thread: EntityId, generation: Uuid) -> Option<Uuid> {
        let grant = self.grants.get(&(host, thread))?;
        let reference = grant.registration.reference();
        grant
            .matches(thread, reference, generation)
            .then_some(reference)
    }

    fn authorized_link(
        &self,
        host: Uuid,
        thread: EntityId,
        reference: Uuid,
        cx: &App,
    ) -> Option<&Link> {
        if self.automation.paused.contains(&host) {
            return None;
        }
        let grant = self.grants.get(&(host, thread))?;
        let link = self.links.get(&host)?;
        (grant.matches(thread, reference, link.generation)
            && self
                .automation
                .leases
                .get(&reference)
                .is_none_or(|lease| lease.current(self, cx))
            && !link.endpoint.is_local()
            && link.endpoint.active()
            && link.endpoint.id() == grant.session
            && link.host.session_id() == grant.session
            && link.configuration == grant.configuration
            && self.host(host, cx)?.session_id() == grant.configuration)
            .then_some(link)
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
        let Ok(target) = self.selected_target(cx) else {
            self.failed(
                t("Open an editable Agent conversation in this trusted local workspace."),
                cx,
            );
            return;
        };
        let Some(intent) = GrantIntent::for_endpoint(self, id, cx)
            .filter(|intent| intent.thread == Some(target.thread_id()) && !intent.granted())
        else {
            self.failed("Connect to the server before adding it to Agent.", cx);
            return;
        };
        let owner = cx.weak_entity();
        // Focusing the draft can update this panel in the same dock. Never keep it
        // borrowed across the edit or let a newly selected conversation inherit it.
        window.defer(cx, move |window, cx| {
            let Some(panel) = owner.upgrade() else { return };
            let current = |state: &ServerPanel, cx: &App| {
                target.is_current(cx)
                    && state.current_thread(cx) == Some(target.thread_id())
                    && state
                        .links
                        .get(&intent.host)
                        .is_some_and(|link| link.generation == intent.generation)
            };
            let registration = panel.update(cx, |state, cx| {
                ensure!(
                    current(state, cx)
                        && GrantIntent::capture(state, intent.host, cx) == Some(intent),
                    EXPIRED
                );
                state.register_share(&target, intent.host, &folder, window.window_handle(), cx)
            });
            let Ok(reference) = registration else {
                panel.update(cx, |state, cx| {
                    state.failed(
                        "The SSH connection or conversation changed. Reopen the menu.",
                        cx,
                    )
                });
                return;
            };
            let caption = panel
                .read(cx)
                .host(intent.host, cx)
                .map(|host| {
                    let prefix = if host.production {
                        format!("{} · ", t("Production"))
                    } else {
                        String::new()
                    };
                    let title = if host.name.is_empty() {
                        t("Server")
                    } else {
                        &host.name
                    };
                    format!("{prefix}{}", policy::redact(title, false, false, 80))
                })
                .unwrap_or_else(|| t("Server").to_owned());
            let added =
                agent_ui::append_ssh_server(&workspace, &caption, reference, window, cx).is_ok();
            panel.update(cx, |state, cx| {
                if !added
                    || !current(state, cx)
                    || state
                        .authorized_link(intent.host, target.thread_id(), reference, cx)
                        .is_none()
                {
                    state.revoke_share(intent.host, target.thread_id(), reference, cx);
                    let message = t("Agent conversation changed. Nothing was shared.");
                    state.failed(message, cx);
                    drop(window.prompt(PromptLevel::Warning, message, None, &[t("OK")], cx));
                    return;
                }
                state.success(t("Server added to this Agent conversation"), cx);
            });
        });
    }

    fn register_share(
        &mut self,
        target: &Target,
        host: Uuid,
        folder: &Path,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Result<Uuid> {
        let thread = target.thread_id();
        let workspace = self.workspace.upgrade().context(EXPIRED)?;
        let link = self.links.get(&host).context(EXPIRED)?;
        let generation = link.generation;
        let label = link.host.target();
        ensure!(
            !label.chars().any(char::is_control) && !policy::contains_credential(&label),
            DENIED
        );
        ensure!(
            target.is_current(cx)
                && workspace.read(cx).project().entity_id() == target.project_id()
                && workspace.entity_id() == target.workspace_id()
                && self.grant_reference(host, thread, generation).is_none()
                && !link.endpoint.is_local()
                && link.endpoint.active()
                && link.host.session_id() == link.endpoint.id()
                && self
                    .host(host, cx)
                    .is_some_and(|profile| profile.session_id() == link.configuration),
            EXPIRED
        );
        let directory = [folder, link.endpoint.home()]
            .into_iter()
            .filter_map(Path::to_str)
            .find(|path| {
                policy::remote_path(path).is_ok()
                    && !policy::private_path(Path::new(path))
                    && !policy::contains_credential(path)
            })
            .context(DENIED)?
            .to_owned();
        let panel = cx.weak_entity();
        let registration = target.share(
            Group::Ssh,
            label,
            if link.host.user.is_empty() {
                t("Read only · Set an SSH user for commands and uploads.")
            } else {
                t("Browse, read, and review each command or upload")
            }
            .to_owned(),
            {
                let panel = panel.clone();
                move |cx| {
                    panel.upgrade().is_some_and(|owner| {
                        let state = owner.read(cx);
                        let Some(reference) = state.grant_reference(host, thread, generation)
                        else {
                            return false;
                        };
                        state.authorized_link(host, thread, reference, cx).is_some()
                            && !matches!(
                                ide_ai::ssh_permission(
                                    &list_inputs(&listed_servers(state, thread, cx)),
                                    None,
                                    cx
                                ),
                                ToolPermissionDecision::Deny(_)
                            )
                    })
                }
            },
            move |call, cx| dispatch(window, panel.clone(), host, call, cx),
            cx,
        )?;
        let reference = registration.reference();
        let watch = cx.spawn(async move |panel, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if !panel
                    .update(cx, |state, cx| {
                        if state.authorized_link(host, thread, reference, cx).is_some() {
                            return true;
                        }
                        state.revoke_share(host, thread, reference, cx);
                        false
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        });
        self.grants.insert(
            (host, thread),
            Grant {
                registration,
                generation,
                session: link.endpoint.id().to_owned(),
                configuration: link.configuration.clone(),
                directory,
                recipient: policy::redact(&target.recipient(), false, false, 120)
                    .replace(['\n', '\t'], " "),
                _watch: watch,
            },
        );
        Audit {
            host,
            thread,
            call: reference,
            action: "Server access",
        }
        .record("Granted", cx);
        cx.notify();
        Ok(reference)
    }

    fn revoke_share(
        &mut self,
        host: Uuid,
        thread: EntityId,
        reference: Uuid,
        cx: &mut Context<Self>,
    ) {
        let key = (host, thread);
        if self
            .grants
            .get(&key)
            .is_some_and(|grant| grant.registration.reference() == reference)
        {
            self.automation.retire(reference);
            self.grants.remove(&key);
            Audit {
                host,
                thread,
                call: reference,
                action: "Server access",
            }
            .record("Revoked", cx);
            self.success(t("Agent access revoked"), cx);
        }
    }

    pub(super) fn revoke_agent(&mut self, host: Uuid, cx: &mut Context<Self>) {
        let references = self
            .grants
            .iter()
            .filter(|((id, _), _)| *id == host)
            .map(|((_, thread), grant)| (*thread, grant.registration.reference()))
            .collect::<Vec<_>>();
        for (thread, reference) in references {
            self.revoke_share(host, thread, reference, cx);
        }
    }
}

// Target and directory are local policy inputs. The resource host alone builds
// the external list from per-session aliases and opaque references.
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

fn listed_servers(panel: &ServerPanel, thread: EntityId, cx: &App) -> Vec<ListedServer> {
    panel
        .grants
        .iter()
        .filter_map(|((host, owner), grant)| {
            if *owner != thread {
                return None;
            }
            let server_id = grant.registration.reference();
            let link = panel.authorized_link(*host, thread, server_id, cx)?;
            Some(ListedServer {
                server_id,
                target: link.host.target(),
                starting_directory: grant.directory.clone(),
            })
        })
        .collect()
}

fn resource_input(action: &str, mut arguments: Value, reference: Uuid) -> Result<SshInput> {
    let fields = arguments.as_object_mut().context("invalid_arguments")?;
    ensure!(
        fields.iter().all(|(key, value)| match key.as_str() {
            "path" | "command" | "local_path" => value.is_string(),
            "replace" => value.is_boolean(),
            _ => false,
        }),
        "invalid_arguments"
    );
    fields.insert("action".into(), json!(action));
    fields.insert("server_id".into(), json!(reference));
    let input: SshInput = serde_json::from_value(arguments).context("invalid_arguments")?;
    ensure!(
        input.is_valid() && input.action != SshAction::List,
        "invalid_arguments"
    );
    Ok(input)
}

fn allowed_action(host: &Host, action: SshAction) -> bool {
    // An OpenSSH alias may leave the effective account entirely to user configuration.
    !host.user.is_empty() || matches!(action, SshAction::Browse | SshAction::Read)
}

fn dispatch(
    window: AnyWindowHandle,
    panel: WeakEntity<ServerPanel>,
    host: Uuid,
    call: Call,
    cx: &mut App,
) -> Task<Result<Value>> {
    cx.spawn(async move |cx| {
        if matches!(call.action.as_str(), "job" | "cancel") {
            return jobs::status(&panel.upgrade().context(EXPIRED)?, host, &call, cx);
        }
        let action = if call.action == "run" {
            "execute"
        } else {
            &call.action
        };
        let input = resource_input(action, call.arguments.clone(), call.reference)?;
        let context = cx.update(|cx| {
            call.validate(cx)?;
            let owner = panel.upgrade().context(EXPIRED)?;
            let state = owner.read(cx);
            let grant = state.grants.get(&(host, call.thread)).context(EXPIRED)?;
            let link = state
                .authorized_link(host, call.thread, call.reference, cx)
                .context(EXPIRED)?;
            ensure!(allowed_action(&link.host, input.action), "restricted");
            anyhow::Ok(Access {
                window,
                panel,
                dispatched: std::cell::Cell::new(false),
                endpoint: link.endpoint.clone(),
                directory: grant.directory.clone(),
                recipient: grant.recipient.clone(),
                target: link.host.target(),
                production: link.host.production,
                audit: Audit {
                    host,
                    thread: call.thread,
                    call: call.id,
                    action: match input.action {
                        SshAction::List => anyhow::bail!("invalid_arguments"),
                        SshAction::Browse => "Browse folder",
                        SshAction::Read => "Read server file",
                        SshAction::Upload => "Upload project",
                        SshAction::Execute => "Run server command",
                    },
                },
                call,
            })
        })?;
        context.call.set_location({
            let panel = context.panel.clone();
            move |window, cx| {
                let panel = panel.upgrade().context("revoked")?;
                panel.update(cx, |panel, cx| panel.show_ops_audit(host, window, cx));
                Ok(())
            }
        });
        let upload = input.action == SshAction::Upload;
        let monitor = cx.clone();
        let operation = async {
            let output = futures::select_biased! {
                _ = context.call.cancelled().fuse() => Err(anyhow!(EXPIRED)),
                result = context.run(input, cx).fuse() => result,
            }?;
            cx.update(|cx| context.valid(cx))?;
            Ok(output)
        };
        let output = audit_operation(
            context.audit,
            &context.dispatched,
            upload,
            operation,
            &monitor,
        )
        .await?;
        resource_data(&output, &context.target)
    })
}

async fn audit_operation(
    audit: Audit,
    dispatched: &std::cell::Cell<bool>,
    upload: bool,
    operation: impl Future<Output = Result<String>>,
    cx: &AsyncApp,
) -> Result<String> {
    let interrupted = if upload {
        UPLOAD_INTERRUPTED
    } else {
        "Interrupted · verify state"
    };
    // A host timeout can drop this future without polling the worker again.
    // Capture the store now so cancellation doesn't need to re-enter the UI.
    let store = cx.update(|cx| KeyValueStore::global(cx));
    let cancellation = util::defer(|| {
        if dispatched.get() {
            cx.background_spawn(async move {
                audit.write(store, interrupted).await.log_err();
            })
            .detach();
        }
    });
    let outcome = operation.await;
    cancellation.abort();
    cx.update(|cx| match outcome {
        Ok(output) => {
            audit.record(audit_outcome(&output), cx);
            Ok(output)
        }
        Err(_) if dispatched.get() => {
            audit.record(interrupted, cx);
            Err(anyhow!("verify_state"))
        }
        Err(error) => {
            let status = match error.to_string().as_str() {
                DENIED => "Denied",
                EXPIRED => "Revoked",
                _ => "Failed",
            };
            audit.record(status, cx);
            Err(error)
        }
    })
}

fn resource_data(output: &str, target: &str) -> Result<Value> {
    let mut data: Value = serde_json::from_str(output)?;
    ensure!(data["verify_before_retry"] != true, "verify_state");
    let fields = ["untrusted_text", "untrusted_stdout", "untrusted_stderr"];
    for field in fields {
        if let Some(Value::String(text)) = data.get_mut(field) {
            *text = text.replace(target, "[server]");
        }
    }
    // Both streams and JSON escaping count towards the host's single response limit.
    while serde_json::to_vec(&data)?.len() > MAX_OUTPUT {
        let mut trimmed = false;
        for field in fields {
            if let Some(Value::String(text)) = data.get_mut(field)
                && !text.is_empty()
            {
                if field == "untrusted_text" {
                    text.drain(..text.ceil_char_boundary(text.len().div_ceil(2)));
                } else {
                    text.truncate(text.floor_char_boundary(text.len() / 2));
                }
                trimmed = true;
            }
        }
        ensure!(trimmed, "restricted");
        data["truncated"] = Value::Bool(true);
    }
    Ok(data)
}

fn audit_outcome(output: &str) -> &'static str {
    if let Ok(response) = serde_json::from_str::<serde_json::Value>(output) {
        if response["job_id"].is_string() {
            return "Started · verify state";
        }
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

fn watch_ssh_delivery<'a>(
    call: &Call,
    inputs: &[String],
    commands: impl IntoIterator<Item = &'a str>,
    cx: &App,
) -> Result<()> {
    let inputs = inputs.to_vec();
    let commands = commands.into_iter().map(str::to_owned).collect::<Vec<_>>();
    call.watch_delivery_policy(
        move |cx| {
            let allowed = |command| {
                !matches!(
                    ide_ai::ssh_permission(&inputs, command, cx),
                    ToolPermissionDecision::Deny(_)
                )
            };
            if commands.is_empty() {
                allowed(None)
            } else {
                commands
                    .iter()
                    .all(|command| allowed(Some(command.as_str())))
            }
        },
        cx,
    )
}

struct Access {
    window: AnyWindowHandle,
    panel: WeakEntity<ServerPanel>,
    dispatched: std::cell::Cell<bool>,
    call: Call,
    recipient: String,
    endpoint: Endpoint,
    directory: String,
    target: String,
    production: bool,
    audit: Audit,
}

impl Access {
    fn valid(&self, cx: &App) -> Result<Entity<Workspace>> {
        self.call.validate(cx)?;
        let panel = self.panel.upgrade().context(EXPIRED)?;
        let state = panel.read(cx);
        state
            .authorized_link(self.audit.host, self.audit.thread, self.call.reference, cx)
            .context(EXPIRED)?;
        state.workspace.upgrade().context(EXPIRED)
    }

    fn policy(&self, inputs: &[String], command: Option<&str>, cx: &App) -> Result<bool> {
        // A new deny rule invalidates the delivery permit too. Preserve the
        // reason for the decision when the pending review is answered.
        let needs_review = match ide_ai::ssh_permission(inputs, command, cx) {
            ToolPermissionDecision::Deny(_) => return Err(anyhow!(DENIED)),
            ToolPermissionDecision::Confirm => true,
            ToolPermissionDecision::Allow => false,
        };
        self.valid(cx)?;
        Ok(needs_review)
    }

    async fn run(&self, input: SshInput, cx: &mut AsyncApp) -> Result<String> {
        let path = request_path(&self.directory, input.path.as_deref())?;
        let path = path.as_str();
        let command = input.command.as_deref();
        let mut inputs = vec![
            self.call.action.clone(),
            self.call.reference.to_string(),
            self.target.clone(),
            path.to_owned(),
        ];
        let mut body = format!("{}\n{path}", self.target);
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
        let operation = command.and_then(|command| {
            policy::path_operation(command, path, self.endpoint.home(), self.production)
        });
        if let Some((_, target)) = &operation {
            inputs.push(target.clone());
        }
        cx.update(|cx| self.policy(&inputs, command, cx))?;
        if let Some((kind, target)) = operation.clone() {
            let endpoint = self.endpoint.clone();
            Tokio::spawn_result(cx, async move {
                check_path(&endpoint, kind, Path::new(&target)).await
            })
            .await?;
            risk = Review::Routine;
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
        cx.update(|cx| watch_ssh_delivery(&self.call, &inputs, command, cx))?;
        if cx.update(|cx| self.policy(&inputs, command, cx))? && risk == Review::Routine {
            risk = Review::Policy;
        }
        if matches!(input.action, SshAction::Execute | SshAction::Upload) {
            let answer = self
                .window
                .update(cx, |_, window, cx| {
                    let workspace = self.valid(cx)?;
                    ensure!(active(&workspace, cx), EXPIRED);
                    self.audit.record("Awaiting approval", cx);
                    anyhow::Ok(
                        ReviewText {
                            title: t("Review SSH operation"),
                            detail: format!(
                                "{} #{} · {} · {}{}\n{}",
                                self.recipient,
                                self.audit.thread.as_u64(),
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
            cx.update(|cx| self.policy(&inputs, command, cx))?;
        }
        if let Some(upload) = &upload {
            upload.recheck(self, cx).await?;
        }
        if shell.is_some() {
            let endpoint = self.endpoint.clone();
            let directory = PathBuf::from(path);
            let live = self.call.is_live();
            Tokio::spawn_result(cx, async move {
                ensure!(live() && endpoint.active(), EXPIRED);
                ensure!(
                    endpoint.canonical(&directory).await? == directory
                        && endpoint
                            .stat(&directory)
                            .await?
                            .is_some_and(|entry| entry.kind == Kind::Directory),
                    "stale"
                );
                Ok(())
            })
            .await?;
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
                        .authorized_link(
                            self.audit.host,
                            self.audit.thread,
                            self.call.reference,
                            cx,
                        )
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
        let progress = (self.call.action == "run").then(jobs::Progress::default);
        let worker = cx.update(|cx| {
            self.policy(&inputs, command, cx)?;
            let panel = self.panel.upgrade().context(EXPIRED)?;
            let state = panel.read(cx);
            let link = state.authorized_link(self.audit.host, self.audit.thread, self.call.reference, cx).context(EXPIRED)?;
            let endpoint = link.endpoint.clone();
            let live = self.call.is_live();
            if self.call.action == "run" {
                ensure!(state.automation.jobs.len()<16,"busy");
            }
            let mark_dispatched = || {
                self.call.mark_dispatched();
                self.dispatched.set(true);
            };
            let worker = if let Some((kind, target)) = &operation && *kind != PathOperation::Metadata {
                let kind = *kind;
                let target = PathBuf::from(target);
                mark_dispatched();
                Tokio::spawn_result(cx, async move {
                    run_path(&endpoint, kind, &target, || live()).await
                        .context("SFTP operation failed. Verify the path before retrying.")
                })
            } else if let Some(shell) = shell {
                let process = link.command(
                    &shell,
                    #[cfg(windows)]
                    command_session.as_ref().context(EXPIRED)?,
                ).context("SSH command unavailable on this connection.")?;
                let progress = progress.clone();
                mark_dispatched();
                Tokio::spawn_result(cx, async move {
                    if let Some((kind, target)) = operation {
                        check_path(&endpoint, kind, Path::new(&target)).await?;
                    }
                    ensure!(endpoint.active() && live(), EXPIRED);
                    execute_with_progress(process, progress).await
                })
            } else if let Some(upload) = upload {
                mark_dispatched();
                upload.start(endpoint, live, cx)
            } else {
                let path = PathBuf::from(path);
                Tokio::spawn_result(cx, async move {
                    ensure!(endpoint.active() && live(), EXPIRED);
                    tokio::time::timeout(Duration::from_secs(30), inspect(endpoint, path, input.action)).await
                        .map_err(|_| anyhow!("Server read timed out."))?
                        .map_err(|_| anyhow!("Cannot read this server path. Verify file type, permissions and connection."))
                })
            };
            self.audit.record("Approved once", cx);
            anyhow::Ok(worker)
        })?;
        if let Some(progress) = progress {
            return cx.update(|cx| jobs::launch(self, worker, progress, inputs, cx));
        }
        let output = worker.await?;
        cx.update(|cx| self.policy(&inputs, command, cx))?;
        Ok(output)
    }
}

fn request_path(directory: &str, path: Option<&str>) -> Result<String> {
    let path = match path {
        Some(path) if !path.starts_with('/') => {
            format!("{}/{path}", directory.trim_end_matches('/'))
        }
        Some(path) => path.to_owned(),
        None => directory.to_owned(),
    };
    policy::remote_path(&path).context("invalid_arguments")?;
    ensure!(
        !policy::private_path(Path::new(&path)) && !policy::contains_credential(&path),
        DENIED
    );
    Ok(path)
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

async fn run_path(
    endpoint: &Endpoint,
    operation: PathOperation,
    path: &Path,
    live: impl Fn() -> bool,
) -> Result<String> {
    check_path(endpoint, operation, path).await?;
    ensure!(live(), EXPIRED);
    let mut truncated = false;
    let text = match operation {
        PathOperation::CreateDirectory => {
            endpoint
                .transfer_mkdir(path, || {
                    ensure!(live(), EXPIRED);
                    Ok(())
                })
                .await?;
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
                let item = json!({"name":name,"kind":entry.kind,"bytes":entry.size});
                bytes += item.to_string().len() + 1;
                if bytes > MAX_OUTPUT - 128 || names.len() >= 200 {
                    truncated = true;
                    return false;
                }
                names.push(item);
            }
            true
        })
        .await?;
    Ok(json!({"untrusted_entries":names,"truncated":truncated}).to_string())
}

async fn drain(stream: impl AsyncRead + Unpin) -> Result<(String, bool)> {
    drain_updates(stream, None).await
}

async fn drain_updates(
    mut stream: impl AsyncRead + Unpin,
    progress: Option<jobs::Progress>,
) -> Result<(String, bool)> {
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
        if let Some(progress) = &progress {
            progress.update(size, &output);
        }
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

pub(crate) async fn execute(command: Command) -> Result<String> {
    execute_with_progress(command, None).await
}
async fn execute_with_progress(
    mut command: Command,
    progress: Option<jobs::Progress>,
) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(600), async move {
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().context(INTERRUPTED)?;
        let stderr = child.stderr.take().context(INTERRUPTED)?;
        let (output, errors, status) =
            tokio::try_join!(drain_updates(stdout, progress), drain(stderr), async {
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
