use super::diagnostics::{self, valid_service};
use super::*;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{cell::Cell, rc::Rc};
#[cfg(windows)]
use transport::Login;
use transport::Session;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_profiles_are_candidates_and_duplicates_are_not_ranked() {
        let mut catalog = Catalog::default();
        let uat = Host {
            name: "投标 UAT".into(),
            user: "deploy".into(),
            address: "uat.example".into(),
            ..Host::default()
        };
        let prod = Host {
            name: uat.name.clone(),
            production: true,
            ..Host::default()
        };
        catalog.hosts.extend([
            uat,
            prod,
            Host {
                name: "投标 UAT2".into(),
                favorite: true,
                ..Host::default()
            },
        ]);
        assert_eq!(
            candidates(&catalog, "查投标 UAT 和投标 UAT2", Some("投标 UAT")).len(),
            3
        );
        let found = candidates(&catalog, "查投标 UAT 的服务", Some("投标 UAT"));
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|item| item.production));
        assert!(candidates(&catalog, "投标 UAT2", Some("投标 UAT")).is_empty());
        assert!(candidates(&catalog, "检查日志", Some("投标 UAT")).is_empty());
        assert!(candidates(&catalog, "uat.example", None).is_empty());
        assert!(candidates(&catalog, "投标 UAT", Some("uat.example")).is_empty());
        assert!(mentioned("看看投标 UAT的日志", "投标 UAT"));
    }

    #[test]
    fn diagnostic_paths_cannot_escape_the_approved_directory() {
        let host = Host {
            directory: "/srv/app/logs".into(),
            ..Host::default()
        };
        let range = Range::new(&host, Some("knowledge"), 15).expect("scope");
        assert!(range.path("knowledge.log").is_ok());
        for path in ["../log", "/etc/passwd", "/srv/app/logs2/a", ".env", "a\\b"] {
            assert!(range.path(path).is_err(), "{path}");
        }
    }
}

pub(crate) const STORE_KEY: &str = "luma.servers.diagnostics.v1";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    host: Uuid,
    configuration: String,
    name: String,
    project: ProjectIdentity,
    provider: String,
    pin: String,
    scope: Range,
    expires: i64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ProjectIdentity {
    workspace: i64,
    root: PathBuf,
    account: Option<u64>,
    directory: String,
}

impl ProjectIdentity {
    fn capture(workspace: &Entity<Workspace>, cx: &App) -> Result<Self> {
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        let mut trees = project.visible_worktrees(cx);
        let tree = trees.next().context("restricted")?.read(cx);
        ensure!(
            project.is_local()
                && !project.is_shared()
                && trees.next().is_none()
                && !tree.is_single_file(),
            "restricted"
        );
        let root = tree.abs_path().to_path_buf();
        let workspace_id = workspace.database_id().map(i64::from).unwrap_or_default();
        Ok(Self {
            workspace: workspace_id,
            root,
            account: workspace.client().user_id(),
            directory: String::new(),
        })
    }

    fn verify(mut self) -> Result<Self> {
        let metadata = self.root.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && self.root.canonicalize()? == self.root,
            "restricted"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            self.directory = format!("{}-{}", metadata.dev(), metadata.ino());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            self.directory = metadata.creation_time().to_string();
        }
        Ok(self)
    }

    fn current(&self, workspace: &Entity<Workspace>, cx: &App) -> bool {
        Self::capture(workspace, cx).is_ok_and(|now| {
            now.root == self.root && now.account == self.account && now.workspace == self.workspace
        })
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Range {
    #[serde(default)]
    pub alias: Option<String>,
    pub service: Option<String>,
    pub minutes: u64,
    pub root: Option<String>,
    pub logs: Vec<PathBuf>,
    pub downloads: Option<String>,
}

impl Range {
    pub(super) fn system() -> Self {
        Self {
            alias: None,
            service: None,
            minutes: 15,
            root: None,
            logs: Vec::new(),
            downloads: None,
        }
    }
    pub(super) fn new(host: &Host, service: Option<&str>, minutes: u64) -> Result<Self> {
        ensure!(
            service.is_none_or(valid_service) && (1..=120).contains(&minutes),
            "invalid_arguments"
        );
        let root =
            (!host.directory.is_empty() && host.directory != "/").then(|| host.directory.clone());
        let mut scope = Self {
            alias: None,
            service: service.map(str::to_owned),
            minutes,
            root,
            logs: Vec::new(),
            downloads: None,
        };
        if let Some(root) = &scope.root {
            request_path(root, None)?;
            if let Some(service) = service {
                scope.logs.push(scope.path(&format!("{service}.log"))?);
                scope.logs.push(scope.path("nginx-error.log")?);
            }
        }
        Ok(scope)
    }

    pub(super) fn path(&self, value: &str) -> Result<PathBuf> {
        let base = self.root.as_deref().context("restricted")?;
        let path = PathBuf::from(request_path(base, Some(value))?);
        ensure!(base != "/" && path.starts_with(base), "restricted");
        Ok(path)
    }

    fn describe(&self) -> String {
        format!(
            "{} · {} min\n{}  {}\n{}\n{}  {}",
            self.service.as_deref().unwrap_or_else(|| t("System")),
            self.minutes,
            t("Read only"),
            self.root.as_deref().unwrap_or_else(|| t("System only")),
            self.logs
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            t("Download"),
            self.downloads
                .as_deref()
                .unwrap_or_else(|| t("Ask every time"))
        )
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    pub(crate) paused: std::collections::HashSet<Uuid>,
    pub(crate) commands: HashMap<Uuid, (String, Uuid, Session)>,
    waiting: HashMap<Uuid, Rc<Cell<usize>>>,
    pub(super) jobs: HashMap<Uuid, super::jobs::Job>,
    pub(super) changes: HashMap<Uuid, super::artifacts::Proposal>,
    pub(super) leases: HashMap<Uuid, Lease>,
}

impl Sessions {
    pub(crate) fn has_waiters(&self, id: Uuid) -> bool {
        self.waiting.contains_key(&id)
    }
    pub(crate) fn stop_waiting(&mut self, id: Uuid) {
        self.waiting.remove(&id);
    }
    pub(crate) fn command_ready(&self, id: Uuid) -> bool {
        self.commands.contains_key(&id)
    }

    pub(crate) fn disconnect(&mut self, id: Uuid) {
        self.waiting.remove(&id);
        self.commands.remove(&id);
        self.leases.retain(|_, lease| lease.binding.host != id);
        self.jobs.retain(|_, job| job.host != id);
        self.changes.retain(|_, proposal| proposal.host != id);
    }

    pub(crate) fn retire(&mut self, reference: Uuid) {
        self.leases.remove(&reference);
        self.jobs.retain(|_, job| job.reference != reference);
        self.changes
            .retain(|_, proposal| proposal.reference != reference);
    }
}

fn mentioned(text: &str, name: &str) -> bool {
    let word = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '@');
    !name.is_empty()
        && text.match_indices(name).any(|(index, _)| {
            let left = text.get(..index).and_then(|s| s.chars().next_back());
            let right = text
                .get(index + name.len()..)
                .and_then(|s| s.chars().next());
            !left.is_some_and(word) && !right.is_some_and(word)
        })
}

fn candidates(catalog: &Catalog, prompt: &str, alias: Option<&str>) -> Vec<Host> {
    let matches: Vec<_> = catalog
        .hosts
        .iter()
        .filter(|host| {
            !host.name.trim().is_empty()
                && mentioned(prompt, &host.name)
                && !policy::contains_credential(&host.name)
        })
        .map(|host| catalog.resolved(host))
        .collect();
    // A provider can quote an alias, but cannot resolve a collision on the user's behalf.
    if alias.is_some_and(|alias| !matches.iter().any(|host| host.name == alias)) {
        Vec::new()
    } else {
        matches
    }
}

fn safe_label(host: &Host) -> String {
    let account = host.user.chars().next().unwrap_or('?');
    format!(
        "{} · {} · {}… · {}",
        host.group,
        host.name,
        account,
        if host.production {
            t("Production")
        } else {
            t("Non-production")
        }
    )
}

pub(crate) fn public_identity(host: &Host) -> Result<Option<String>> {
    Ok(verified_key(host)?.map(|(digest, _)| digest))
}

pub(crate) fn verified_key(host: &Host) -> Result<Option<(String, String)>> {
    let file = paths::data_dir().join("servers/known_hosts");
    if !file.try_exists()? || host.auth == Auth::Alias {
        return Ok(None);
    }
    ensure!(file.metadata()?.len() < 8 * 1024 * 1024, "restricted");
    let known = std::fs::read_to_string(file)?;
    let target = if host.port == 22 {
        host.address.clone()
    } else {
        format!("[{}]:{}", host.address, host.port)
    };
    // A revoked key must never become usable by narrowing the trust file.
    ensure!(
        !known
            .lines()
            .any(|line| line.trim_start().starts_with("@revoked")),
        "stale"
    );
    let mut keys = known.lines().filter_map(|line| {
        let mut columns = line.split_ascii_whitespace();
        if !columns.next()?.eq_ignore_ascii_case(&target) {
            return None;
        }
        Some((columns.next()?, columns.next()?))
    });
    let Some((algorithm, key)) = keys.next() else {
        return Ok(None);
    };
    ensure!(keys.all(|item| item == (algorithm, key)), "stale");
    let mut hash = Sha256::new();
    hash.update(format!("{target} {algorithm} {key}"));
    // A changed jump host must invalidate the chain, even if the final host is unchanged.
    if !host.via.is_empty() {
        hash.update(known.as_bytes());
    }
    Ok(Some((
        format!("{:x}", hash.finalize()),
        format!("{target} {algorithm} {key}\n"),
    )))
}

async fn identity(host: &Host, cx: &AsyncApp) -> Result<Option<String>> {
    let host = host.clone();
    cx.background_spawn(async move { public_identity(&host) })
        .await
}

impl Binding {
    fn valid(&self, host: &Host, project: &ProjectIdentity, provider: &str) -> bool {
        self.host == host.id
            && self.name == host.name
            && self.configuration == host.session_id()
            && self.project == *project
            && self.provider == provider
            && self.expires > Utc::now().timestamp()
            && !self.pin.is_empty()
            && !host.user.is_empty()
            && host.auth != Auth::Alias
    }
}

#[derive(Clone)]
pub(super) struct Lease {
    binding: Binding,
    pub(super) persistent: bool,
    pub(super) once: bool,
    pub(super) remote_time: Option<chrono::DateTime<chrono::FixedOffset>>,
}

impl Lease {
    pub(super) async fn verify_identity(&self, host: &Host, cx: &AsyncApp) -> Result<()> {
        let project = self.binding.project.clone();
        let verified = cx.background_spawn(async move { project.verify() }).await?;
        ensure!(
            verified == self.binding.project
                && host.session_id() == self.binding.configuration
                && identity(host, cx).await?.as_ref() == Some(&self.binding.pin),
            "stale"
        );
        Ok(())
    }

    pub(super) fn scope(&self) -> &Range {
        &self.binding.scope
    }

    pub(super) fn current(&self, panel: &ServerPanel, cx: &App) -> bool {
        let binding = &self.binding;
        let Some(workspace) = panel.workspace.upgrade() else {
            return false;
        };
        !panel.automation.paused.contains(&binding.host)
            && active(&workspace, cx)
            && binding.project.current(&workspace, cx)
            && binding.expires > Utc::now().timestamp()
            && panel.host(binding.host, cx).is_some_and(|host| {
                host.session_id() == binding.configuration && host.name == binding.name
            })
            && (!self.persistent || panel.registry.read(cx).bindings.contains(binding))
    }
}

#[derive(Default)]
struct PendingRevocations(std::collections::HashSet<Uuid>);
impl Global for PendingRevocations {}

pub(crate) fn persist(
    registry: &Entity<Registry>,
    host: Uuid,
    binding: Option<Binding>,
    cx: &mut App,
) -> Result<Task<Result<()>>> {
    registry.update(cx, |state, cx| {
        ensure!(state.loaded, "busy");
        if state.saving_bindings {
            ensure!(binding.is_none(), "busy");
            // Invalidate current leases synchronously. The in-flight save must not
            // republish its older snapshot while this removal is waiting to persist.
            state.bindings.retain(|entry| entry.host != host);
            let revoked = cx.default_global::<PendingRevocations>();
            revoked.0.insert(host);
            cx.notify();
            let (send, receive) = futures::channel::oneshot::channel();
            cx.spawn(async move |registry, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    let Some(registry) = registry.upgrade() else {
                        return;
                    };
                    if registry.read_with(cx, |state, _| state.saving_bindings) {
                        continue;
                    }
                    let result = cx.update(|cx| persist(&registry, host, None, cx));
                    let result = match result {
                        Ok(task) => task.await,
                        Err(error) => Err(error),
                    };
                    if send.send(result).is_err() {
                        log::debug!("SSH permission window closed");
                    }
                    break;
                }
            })
            .detach();
            return Ok(cx.spawn(async move |_, _| receive.await.context(EXPIRED)?));
        }
        let removing = binding.is_none();
        if !removing {
            ensure!(
                !cx.default_global::<PendingRevocations>().0.contains(&host),
                "busy"
            );
        }
        let mut next = state.bindings.clone();
        next.retain(|entry| {
            entry.expires > Utc::now().timestamp()
                && (entry.host != host
                    || binding.as_ref().is_some_and(|new| {
                        new.project != entry.project || new.provider != entry.provider
                    }))
        });
        if let Some(binding) = binding {
            ensure!(
                binding.project.workspace != 0
                    && !binding.provider.is_empty()
                    && !binding.pin.is_empty(),
                "restricted"
            );
            next.push(binding);
        } else {
            state.bindings = next.clone();
            cx.notify();
        }
        let store = KeyValueStore::global(cx);
        let data = serde_json::to_string(&next)?;
        state.saving_bindings = true;
        let (send, receive) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = store.write_kvp(STORE_KEY.into(), data).await;
            this.update(cx, |state, cx| {
                state.saving_bindings = false;
                if result.is_ok() {
                    let pending = cx.default_global::<PendingRevocations>();
                    if removing {
                        pending.0.remove(&host);
                    }
                    next.retain(|entry| !pending.0.contains(&entry.host));
                    state.bindings = next;
                } else {
                    state.error = Some(
                        t("Could not save Agent permissions. Check before restarting.").into(),
                    );
                }
                cx.notify();
            })
            .log_err();
            if send.send(result).is_err() {
                log::debug!("SSH permission dialog closed");
            }
        })
        .detach();
        Ok(cx.spawn(async move |_, _| receive.await.context("revoked")?))
    })
}

async fn choose(
    panel: &Entity<ServerPanel>,
    window: AnyWindowHandle,
    target: &Target,
    call: &Call,
    prompt: &str,
    cx: &mut AsyncApp,
) -> Result<(Host, Lease, bool)> {
    let alias = call.arguments["alias"].as_str();
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .context(EXPIRED)?;
    let project = cx.update(|cx| ProjectIdentity::capture(&workspace, cx))?;
    let project = cx.background_spawn(async move { project.verify() }).await?;
    let mut matches = panel.read_with(cx, |panel, cx| {
        let registry = panel.registry.read(cx);
        let mut matches = candidates(&registry.catalog, prompt, None);
        let mut quoted = alias.is_none_or(|name| matches.iter().any(|host| host.name == name));
        for permission in &registry.bindings {
            let Some(name) = permission
                .scope
                .alias
                .as_deref()
                .filter(|name| mentioned(prompt, name))
            else {
                continue;
            };
            let Some(host) = panel.host(permission.host, cx) else {
                continue;
            };
            if !permission.valid(
                &host,
                &project,
                target.ssh_profile().as_deref().unwrap_or_default(),
            ) {
                continue;
            }
            quoted |= alias == Some(name);
            if !matches.iter().any(|candidate| candidate.id == host.id) {
                matches.push(host);
            }
        }
        if !quoted {
            matches.clear();
        }
        matches
    });
    ensure!(!matches.is_empty(), "not_shared");
    let host = if matches.len() == 1 {
        matches.pop().context("restricted")?
    } else {
        let mut options = vec![t("Cancel").to_owned()];
        options.extend(matches.iter().map(safe_label));
        let choice = window
            .update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Warning,
                    t("Choose the SSH target"),
                    Some(&target.recipient()),
                    &options.iter().map(String::as_str).collect::<Vec<_>>(),
                    cx,
                )
            })?
            .await?;
        matches
            .get(choice.checked_sub(1).context(DENIED)?)
            .cloned()
            .context(DENIED)?
    };
    ensure!(
        host.auth != Auth::Alias && !host.user.is_empty(),
        "restricted"
    );
    ensure!(
        !panel.read_with(cx, |panel, _| panel.automation.paused.contains(&host.id)),
        "restricted"
    );
    cx.update(|cx| call.claim_ssh_target(host.id, cx))?;
    let pin = identity(&host, cx).await?;
    let saved = panel.read_with(cx, |panel, cx| {
        panel
            .registry
            .read(cx)
            .bindings
            .iter()
            .find(|binding| {
                binding.valid(
                    &host,
                    &project,
                    target.ssh_profile().as_deref().unwrap_or_default(),
                )
            })
            .cloned()
    });
    let service = call.arguments["service"].as_str();
    let minutes = call.arguments["minutes"]
        .as_u64()
        .unwrap_or_else(|| saved.as_ref().map_or(15, |binding| binding.scope.minutes));
    let requested = Range::new(&host, service, minutes)?;
    let policy_inputs = vec![
        "ssh.resolve".to_string(),
        host.target(),
        host.name.clone(),
        host.directory.clone(),
        service.unwrap_or_default().into(),
    ];
    let confirm = cx.update(|cx| {
        call.check_policy(&policy_inputs, cx)?;
        match ide_ai::ssh_permission(&policy_inputs, None, cx) {
            ToolPermissionDecision::Deny(_) => Err(anyhow!(DENIED)),
            ToolPermissionDecision::Confirm => Ok(true),
            ToolPermissionDecision::Allow => Ok(false),
        }
    })?;
    if let Some(binding) = saved {
        ensure!(Some(&binding.pin) == pin.as_ref(), "stale");
        if service.is_none_or(|item| Some(item) == binding.scope.service.as_deref())
            && minutes <= binding.scope.minutes
            && !confirm
        {
            return Ok((
                host,
                Lease {
                    binding,
                    persistent: true,
                    once: false,
                    remote_time: None,
                },
                false,
            ));
        }
    }
    ensure!(
        service.is_none_or(|service| mentioned(prompt, service)),
        "restricted"
    );
    let detail = format!(
        "{}\n{} · {}\n{}\n{}",
        safe_label(&host),
        host.target(),
        target.recipient(),
        project.root.display(),
        requested.describe()
    );
    let choice = window
        .update(cx, |_, window, cx| {
            let mut choices = vec![t("Cancel"), t("Allow once"), t("This conversation")];
            if !confirm
                && project.workspace != 0
                && !target
                    .ssh_profile()
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
            {
                choices.push(t("Auto-diagnose this project for 30 days"));
            }
            window.prompt(
                PromptLevel::Warning,
                t("Allow read-only SSH diagnostics?"),
                Some(&detail),
                &choices,
                cx,
            )
        })?
        .await?;
    ensure!((1..=3).contains(&choice), DENIED);
    let binding = Binding {
        host: host.id,
        configuration: host.session_id(),
        name: host.name.clone(),
        project,
        provider: target.ssh_profile().as_deref().unwrap_or_default().into(),
        pin: pin.unwrap_or_default(),
        scope: requested,
        expires: Utc::now().timestamp() + if choice == 3 { 30 * 86400 } else { 1800 },
    };
    Ok((
        host,
        Lease {
            binding,
            persistent: false,
            once: choice == 1,
            remote_time: None,
        },
        choice == 3,
    ))
}

impl ServerPanel {
    pub(super) fn can_bind_connected(&self, host: &Host) -> bool {
        self.channel_matches(host)
            && self
                .channel(host.id)
                .is_some_and(|(_, session, _)| session.pin.is_some())
    }
    fn channel_matches(&self, host: &Host) -> bool {
        let configuration = host.session_id();
        self.links
            .get(&host.id)
            .is_some_and(|link| link.configuration == configuration && link.endpoint.active())
            || self
                .automation
                .commands
                .get(&host.id)
                .is_some_and(|(session, _, _)| *session == configuration)
    }

    fn channel(&self, id: Uuid) -> Option<(Uuid, &Session, Option<&Endpoint>)> {
        if let Some(link) = self.links.get(&id).filter(|link| link.endpoint.active()) {
            return Some((link.generation, &link.session, Some(&link.endpoint)));
        }
        let (_, generation, session) = self.automation.commands.get(&id)?;
        #[cfg(unix)]
        if !session.control.exists() {
            return None;
        }
        Some((*generation, session, None))
    }

    fn start_diagnostic_connection(
        &mut self,
        host: Host,
        lease: Lease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Rc<Cell<usize>> {
        let id = host.id;
        if let Some(count) = self.automation.waiting.get(&id) {
            count.set(count.get() + 1);
            return count.clone();
        }
        let count = Rc::new(Cell::new(1));
        if self.pending.contains_key(&id) {
            return count;
        }
        self.revoke_agent(id, cx);
        self.links.remove(&id);
        self.automation.commands.remove(&id);
        let key = host.session_id();
        let owner = self.workspace.clone();
        self.automation.waiting.insert(id, count.clone());
        let watchers = count.clone();
        let task = cx.spawn_in(window, async move |state, cx| {
            let monitor = cx.clone();
            let cancelled = async {
                loop {
                    if watchers.get() == 0
                        || !state
                            .read_with(&monitor, |state, cx| lease.current(state, cx))
                            .unwrap_or(false)
                    {
                        return Err(anyhow!(EXPIRED));
                    }
                    monitor
                        .background_executor()
                        .timer(Duration::from_millis(75))
                        .await;
                }
            };
            let result = smol::future::or(
                Session::connect_channels(&host, owner, &lease.binding.pin, cx),
                cancelled,
            )
            .await;
            state
                .update(cx, |panel, cx| {
                    panel.pending.remove(&id);
                    panel.automation.waiting.remove(&id);
                    cx.notify();
                    if watchers.get() == 0 || !lease.current(panel, cx) {
                        return;
                    }
                    match result {
                        Ok((session, endpoint)) => {
                            let generation = Uuid::new_v4();
                            if let Some(endpoint) = endpoint {
                                panel
                                    .queue
                                    .update(cx, |queue, cx| queue.bind(endpoint.clone(), cx));
                                panel.links.insert(
                                    id,
                                    Link {
                                        configuration: host.session_id(),
                                        host,
                                        session,
                                        endpoint,
                                        generation,
                                    },
                                );
                                panel.success(t("SFTP connected"), cx);
                            } else {
                                panel
                                    .automation
                                    .commands
                                    .insert(id, (host.session_id(), generation, session));
                                panel.success(t("SSH connected · SFTP unavailable"), cx);
                            }
                            panel.watch_diagnostic_channel(id, generation, cx);
                        }
                        Err(error) => panel.failed(&error.to_string(), cx),
                    }
                })
                .log_err();
        });
        self.pending.insert(id, (key, task));
        self.status = Some((t("Verifying SSH identity…").into(), Color::Muted));
        cx.notify();
        count
    }

    fn watch_diagnostic_channel(&self, id: Uuid, generation: Uuid, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut idle = std::time::Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if !this
                    .update(cx, |state, cx| {
                        if let Some((current, _, endpoint)) = state.channel(id) {
                            if current != generation {
                                return false;
                            }
                            if state.grants.keys().any(|(host, _)| *host == id)
                                || endpoint.is_some_and(|endpoint| {
                                    state.queue.read(cx).active_for(endpoint.id())
                                })
                                || state
                                    .terminals
                                    .iter()
                                    .any(|(host, tab)| *host == id && tab.upgrade().is_some())
                            {
                                idle = std::time::Instant::now();
                            }
                            if idle.elapsed() < Duration::from_secs(300) {
                                return true;
                            }
                        } else if state
                            .links
                            .get(&id)
                            .is_none_or(|link| link.generation != generation)
                            && state
                                .automation
                                .commands
                                .get(&id)
                                .is_none_or(|(_, current, _)| *current != generation)
                        {
                            return false;
                        }
                        state.revoke_agent(id, cx);
                        state.links.remove(&id);
                        state.automation.commands.remove(&id);
                        state.status = Some((t("SSH disconnected").into(), Color::Muted));
                        cx.notify();
                        false
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn diagnostic_lease(
        &self,
        host: Uuid,
        thread: EntityId,
        reference: Uuid,
        cx: &App,
    ) -> Option<&Lease> {
        let lease = self.automation.leases.get(&reference)?;
        let grant = self.grants.get(&(host, thread))?;
        let (generation, session, _) = self.channel(host)?;
        (self.channel_matches(&self.host(host, cx)?)
            && lease.current(self, cx)
            && session.pin.as_ref() == Some(&lease.binding.pin)
            && grant.matches(thread, reference, generation))
        .then_some(lease)
    }

    fn register_diagnostics(
        &mut self,
        target: &Target,
        lease: Lease,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Result<Uuid> {
        let host = lease.binding.host;
        let thread = target.thread_id();
        let (generation, session, endpoint) = self.channel(host).context(EXPIRED)?;
        ensure!(
            lease.current(self, cx) && session.pin.as_ref() == Some(&lease.binding.pin),
            EXPIRED
        );
        let profile = self.host(host, cx).context(EXPIRED)?;
        let directory = lease
            .scope()
            .root
            .clone()
            .or_else(|| endpoint?.home().to_str().map(str::to_owned))
            .unwrap_or_else(|| "/".into());
        request_path(&directory, None)?;
        let panel = cx.weak_entity();
        let valid = panel.clone();
        let reference = Rc::new(Cell::new(Uuid::nil()));
        let check = reference.clone();
        let registration = target.share(
            Group::Ssh,
            format!("{} · {}", profile.title(), profile.target()),
            t("Read-only diagnostics · changes require approval").to_owned(),
            move |cx| {
                valid.upgrade().is_some_and(|entity| {
                    entity
                        .read(cx)
                        .diagnostic_lease(host, thread, check.get(), cx)
                        .is_some()
                })
            },
            move |call, cx| dispatch_bound(window, panel.clone(), host, call, cx),
            cx,
        )?;
        let id = registration.reference();
        reference.set(id);
        let watch = cx.spawn(async move |panel, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if !panel
                    .update(cx, |state, cx| {
                        if state.diagnostic_lease(host, thread, id, cx).is_some() {
                            return true;
                        }
                        state.revoke_share(host, thread, id, cx);
                        false
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        });
        if let Some(old) = self.grants.get(&(host, thread)) {
            self.automation.retire(old.registration.reference());
        }
        self.grants.insert(
            (host, thread),
            Grant {
                registration,
                generation,
                session: profile.session_id(),
                configuration: profile.session_id(),
                directory,
                recipient: policy::redact(&target.recipient(), false, false, 120)
                    .replace(['\n', '\t'], " "),
                _watch: watch,
            },
        );
        self.automation.leases.insert(id, lease);
        cx.notify();
        Ok(id)
    }
}

async fn ensure_connected(
    panel: &Entity<ServerPanel>,
    host: &Host,
    lease: &mut Lease,
    window: AnyWindowHandle,
    call: &Call,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let id = host.id;
    let count = window.update(cx, |_, window, cx| {
        call.validate(cx)?;
        panel.update(cx, |state, cx| {
            ensure!(lease.current(state, cx), EXPIRED);
            if let Some((_, session, _)) = state.channel(id) {
                ensure!(
                    state.channel_matches(host) && session.pin.as_ref() == Some(&lease.binding.pin),
                    "stale"
                );
                return Ok(None);
            }
            anyhow::Ok(Some(state.start_diagnostic_connection(
                host.clone(),
                lease.clone(),
                window,
                cx,
            )))
        })
    })??;
    let Some(count) = count else { return Ok(true) };
    let _waiting = util::defer(move || count.set(count.get().saturating_sub(1)));
    loop {
        let pending = panel.read_with(cx, |state, cx| {
            call.validate(cx)?;
            ensure!(lease.current(state, cx), EXPIRED);
            anyhow::Ok(state.pending.contains_key(&id))
        })?;
        if !pending {
            break;
        }
        // Test and production executors both need to advance while the OS handles authentication.
        Tokio::spawn(cx, async {
            tokio::time::sleep(Duration::from_millis(30)).await
        })
        .await?;
    }
    let pin = panel
        .read_with(cx, |state, _| {
            state
                .channel(id)
                .and_then(|(_, session, _)| session.pin.clone())
        })
        .context("failed")?;
    ensure!(
        lease.binding.pin.is_empty() || lease.binding.pin == pin,
        "stale"
    );
    lease.binding.pin = pin;
    Ok(false)
}

pub(crate) fn resolve(
    target: Target,
    call: Call,
    prompt: String,
    cx: &mut App,
) -> Task<Result<Value>> {
    cx.spawn(async move |cx| {
        let (panel, window) = cx.update(|cx| {
            call.validate(cx)?;
            cx.windows()
                .into_iter()
                .find_map(|window| {
                    let handle = window.downcast::<workspace::MultiWorkspace>()?;
                    let workspace = handle.read(cx).ok()?.workspace();
                    if workspace.entity_id() != target.workspace_id()
                        || workspace.read(cx).project().entity_id() != target.project_id()
                    {
                        return None;
                    }
                    Some((workspace.read(cx).panel::<ServerPanel>(cx)?, window))
                })
                .context(EXPIRED)
        })?;
        while !panel.read_with(cx, |state, cx| state.registry.read(cx).loaded) {
            panel.read_with(cx, |state, cx| {
                call.validate(cx)?;
                ensure!(state.registry.read(cx).error.is_none(), "failed");
                anyhow::Ok(())
            })?;
            Tokio::spawn(cx, async {
                tokio::time::sleep(Duration::from_millis(30)).await
            })
            .await?;
        }
        let (host, mut lease, remember) =
            choose(&panel, window, &target, &call, &prompt, cx).await?;
        let audit = Audit {
            host: host.id,
            thread: call.thread,
            call: call.id,
            action: "SSH diagnostics",
        };
        let reused = ensure_connected(&panel, &host, &mut lease, window, &call, cx).await?;
        if remember {
            let registry = panel.read_with(cx, |state, _| state.registry.clone());
            cx.update(|cx| {
                call.validate(cx)?;
                persist(&registry, host.id, Some(lease.binding.clone()), cx)
            })?
            .await?;
            lease.persistent = true;
        }
        let reference = panel.update(cx, |state, cx| {
            call.validate(cx)?;
            state.register_diagnostics(&target, lease.clone(), window, cx)
        })?;
        let granted = if lease.persistent {
            "Project authorization"
        } else if lease.once {
            "Approved once"
        } else {
            "Conversation authorization"
        };
        cx.update(|cx| {
            audit.record_access(granted, target.provider(), &host, lease.binding.expires, cx)
        });
        let audit_owner = panel.downgrade();
        let id = host.id;
        call.set_location(move |window, cx| {
            audit_owner.update(cx, |panel, cx| panel.show_ops_audit(id, window, cx))
        });
        let mut data = diagnose(window, &panel, host.id, reference, &call, cx).await?;
        data["log_sources"] = json!(
            lease
                .scope()
                .logs
                .iter()
                .filter_map(|path| path
                    .strip_prefix(lease.scope().root.as_deref()?)
                    .ok()?
                    .to_str())
                .collect::<Vec<_>>()
        );
        data["environment"] = json!(if host.production {
            "production"
        } else {
            "non-production"
        });
        data["reused"] = json!(reused);
        data["alias"] = json!(
            lease
                .scope()
                .alias
                .as_deref()
                .filter(|alias| mentioned(&prompt, alias))
                .unwrap_or(&host.name)
        );
        Ok(data)
    })
}

#[cfg(test)]
pub(crate) async fn authorize_fixture(
    panel: &Entity<ServerPanel>,
    target: &Target,
    host: &Host,
    service: &str,
    cx: &mut gpui::VisualTestContext,
) -> Result<()> {
    let (project, registry) = panel.read_with(cx, |state, cx| {
        anyhow::Ok((
            ProjectIdentity::capture(&state.workspace.upgrade().context(EXPIRED)?, cx)?.verify()?,
            state.registry.clone(),
        ))
    })?;
    let mut scope = Range::new(host, Some(service), 15)?;
    scope.downloads = Some("diagnostics".into());
    let binding = Binding {
        host: host.id,
        configuration: host.session_id(),
        name: host.name.clone(),
        project,
        provider: target.ssh_profile().as_deref().unwrap_or_default().into(),
        pin: public_identity(host)?.context("test host pin")?,
        scope,
        expires: Utc::now().timestamp() + 86400,
    };
    cx.cx
        .update(|cx| persist(&registry, host.id, Some(binding), cx))?
        .await
}

pub(super) async fn review_request(
    window: AnyWindowHandle,
    panel: &Entity<ServerPanel>,
    call: &Call,
    body: String,
    button: &'static str,
    cx: &mut AsyncApp,
) -> Result<()> {
    let answer = window.update(cx, |_, window, cx| {
        call.validate(cx)?;
        let workspace = panel.read(cx).workspace.upgrade().context(EXPIRED)?;
        ensure!(active(&workspace, cx), EXPIRED);
        anyhow::Ok(
            ReviewText {
                title: t("Review SSH operation"),
                detail: format!("{} · #{}", call.action, call.thread.as_u64()),
                body,
                button: Some(button),
            }
            .open(&workspace, window, cx),
        )
    })??;
    answer.await.map_err(|_| anyhow!(DENIED))?;
    cx.update(|cx| call.validate(cx))
}

async fn diagnose(
    window: AnyWindowHandle,
    panel: &Entity<ServerPanel>,
    host_id: Uuid,
    reference: Uuid,
    call: &Call,
    cx: &mut AsyncApp,
) -> Result<Value> {
    let (host, lease) = panel.read_with(cx, |state, cx| {
        let lease = state
            .diagnostic_lease(host_id, call.thread, reference, cx)
            .context(EXPIRED)?;
        let host = state.host(host_id, cx).context(EXPIRED)?;
        anyhow::Ok((host, lease.clone()))
    })?;
    let scope = lease.scope();
    let service = call.arguments["service"]
        .as_str()
        .or(scope.service.as_deref());
    let minutes = call.arguments["minutes"].as_u64().unwrap_or(scope.minutes);
    ensure!(
        service == scope.service.as_deref() && minutes <= scope.minutes,
        "restricted"
    );
    let script = diagnostics::probe(service, minutes)?;
    let mut inputs = vec![
        host.target(),
        host.name.clone(),
        "ssh.diagnose".into(),
        service.unwrap_or_default().into(),
        minutes.to_string(),
    ];
    inputs.extend(scope.logs.iter().map(|path| path.display().to_string()));
    let check = |cx: &App| {
        call.check_policy(&inputs, cx)?;
        let state = panel.read(cx);
        state
            .diagnostic_lease(host.id, call.thread, reference, cx)
            .context(EXPIRED)?;
        let decision = ide_ai::ssh_permission(&inputs, Some(&script), cx);
        ensure!(!matches!(decision, ToolPermissionDecision::Deny(_)), DENIED);
        anyhow::Ok(decision == ToolPermissionDecision::Confirm)
    };
    let confirmed = cx.update(|cx| {
        let confirmed = check(cx)?;
        watch_ssh_delivery(call, &inputs, [script.as_str()], cx)?;
        anyhow::Ok(confirmed)
    })?;
    if confirmed {
        review_request(
            window,
            panel,
            call,
            format!(
                "{}\n{}\n{}\n{script}",
                safe_label(&host),
                host.target(),
                scope.describe()
            ),
            t("Allow once"),
            cx,
        )
        .await?;
    }
    lease.verify_identity(&host, cx).await?;
    #[cfg(windows)]
    let session = {
        let (owner, mut context) = window.update(cx, |_, window, cx| {
            (panel.read(cx).workspace.clone(), window.to_async(cx))
        })?;
        Session::prepare(&host, owner, Login::ReuseOnly, &mut context).await?
    };
    let worker = cx.update(|cx| {
        ensure!(!check(cx)? || confirmed, "restricted");
        let state = panel.read(cx);
        let (_, channel, endpoint) = state.channel(host.id).context(EXPIRED)?;
        #[cfg(unix)]
        let command = channel.diagnostic_command(&host, &script)?;
        #[cfg(windows)]
        let command = {
            use std::process::Stdio;
            ensure!(
                session.pin == channel.pin && host.auth != Auth::Alias,
                "stale"
            );
            let mut command = Command::new(server_core::host::ssh_program()?);
            command
                .args(["-oStrictHostKeyChecking=yes", "-oGlobalKnownHostsFile=none"])
                .args(&session.args)
                .envs(&session.env)
                .args([
                    "-T",
                    "-oClearAllForwardings=yes",
                    "--",
                    &host.address,
                    &script,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };
        let files = scope.logs.clone();
        let endpoint = endpoint.cloned();
        let alive = call.is_live();
        anyhow::Ok(Tokio::spawn_result(cx, async move {
            diagnostics::collect(command, endpoint, files, minutes, move || alive()).await
        }))
    })?;
    let audit = Audit {
        host: host_id,
        call: call.id,
        thread: call.thread,
        action: "SSH diagnostics",
    };
    let result = worker.await;
    let remote_time = result
        .as_ref()
        .ok()
        .and_then(|value| value["remote_time"].as_str())
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok());
    panel.update(cx, |state, _| {
        if let Some(lease) = state.automation.leases.get_mut(&reference) {
            lease.remote_time = remote_time;
        }
    });
    cx.update(|cx| {
        ensure!(!check(cx)? || confirmed, "restricted");
        audit.record(
            if result.as_ref().is_ok_and(|value| value["success"] == true) {
                "Completed"
            } else {
                "Failed"
            },
            cx,
        );
        result
    })
}

fn dispatch_bound(
    window: AnyWindowHandle,
    panel: WeakEntity<ServerPanel>,
    id: Uuid,
    call: Call,
    cx: &mut App,
) -> Task<Result<Value>> {
    cx.spawn(async move |cx| {
        let panel = panel.upgrade().context(EXPIRED)?;
        let lease = panel.read_with(cx, |state, cx| {
            call.validate(cx)?;
            let lease = state
                .diagnostic_lease(id, call.thread, call.reference, cx)
                .context(EXPIRED)?;
            ensure!(!lease.once, "restricted");
            anyhow::Ok(lease.clone())
        })?;
        let profile = panel
            .read_with(cx, |state, cx| state.host(id, cx))
            .context(EXPIRED)?;
        lease.verify_identity(&profile, cx).await?;
        match call.action.as_str() {
            "diagnose" => diagnose(window, &panel, id, call.reference, &call, cx).await,
            "stat" | "tail" | "download" | "diff" | "apply" => {
                super::artifacts::dispatch(window, &panel, id, &lease, &call, cx).await
            }
            "job" | "cancel" => super::jobs::status(&panel, id, &call, cx),
            "read" | "browse" | "run" | "execute" | "upload" => {
                if matches!(call.action.as_str(), "read" | "browse") {
                    lease.scope().path(
                        call.arguments["path"]
                            .as_str()
                            .unwrap_or_else(|| lease.scope().root.as_deref().unwrap_or("/")),
                    )?;
                }
                cx.update(|cx| dispatch(window, panel.downgrade(), id, call, cx))
                    .await
            }
            _ => Err(anyhow!("unsupported")),
        }
    })
}

impl ServerPanel {
    pub(crate) fn revalidate_diagnostics(&mut self, cx: &mut Context<Self>) {
        let invalid = self
            .automation
            .leases
            .iter()
            .filter(|(_, lease)| !lease.current(self, cx))
            .filter_map(|(reference, lease)| {
                self.grants.iter().find_map(|((host, thread), grant)| {
                    (*host == lease.binding.host && grant.registration.reference() == *reference)
                        .then_some((*host, *thread, *reference))
                })
            })
            .collect::<Vec<_>>();
        for (host, thread, reference) in invalid {
            self.revoke_share(host, thread, reference, cx)
        }
    }

    pub(crate) fn diagnostics_enabled(&self, id: Uuid, cx: &App) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        self.registry.read(cx).bindings.iter().any(|binding| {
            binding.host == id
                && binding.project.current(&workspace, cx)
                && binding.expires > Utc::now().timestamp()
                && self
                    .host(id, cx)
                    .is_some_and(|host| host.session_id() == binding.configuration)
        })
    }

    pub(crate) fn forget_diagnostics(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host(id, cx) else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Revoke diagnostics for this host in all projects?"),
            Some(&host.target()),
            &[t("Cancel"), t("Revoke")],
            cx,
        );
        cx.spawn(async move |panel, cx| {
            if answer.await != Ok(1) {
                return Ok(());
            }
            let task = panel.update(cx, |panel, cx| {
                panel.pending.remove(&id);
                panel.revoke_agent(id, cx);
                panel.automation.disconnect(id);
                persist(&panel.registry, id, None, cx)
            })??;
            task.await?;
            panel.update(cx, |panel, cx| panel.success(t("Agent access revoked"), cx))
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn configure_diagnostics(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host(id, cx) else {
            return;
        };
        if self.temporary.iter().any(|item| item.id == id)
            || host.name.trim().is_empty()
            || host.user.is_empty()
            || host.auth == Auth::Alias
        {
            self.failed(
                "Save a named server with an explicit SSH account first.",
                cx,
            );
            return;
        }
        let Ok(target) = self.selected_target(cx) else {
            self.failed(
                "Open a compatible Agent conversation in this project first.",
                cx,
            );
            return;
        };
        if target.ssh_profile().is_none() {
            self.failed(
                "A stable Agent profile is required to remember this authorization.",
                cx,
            );
            return;
        }
        let panel = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            super::permissions::show(panel, target, host, window, cx)
        });
    }
}

pub(super) async fn configure(
    panel: WeakEntity<ServerPanel>,
    host: Host,
    target: Target,
    scope: Range,
    days: u64,
    reuse_only: bool,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> Result<()> {
    let panel = panel.upgrade().context(EXPIRED)?;
    let (workspace, registry) = panel.read_with(cx, |panel, cx| {
        ensure!(
            panel.current_thread(cx) == Some(target.thread_id()) && target.is_current(cx),
            EXPIRED
        );
        ensure!(
            panel
                .host(host.id, cx)
                .is_some_and(|profile| profile.session_id() == host.session_id()),
            "stale"
        );
        anyhow::Ok((
            panel.workspace.upgrade().context(EXPIRED)?,
            panel.registry.clone(),
        ))
    })?;
    ensure!(
        !panel.read_with(cx, |panel, _| panel.automation.paused.contains(&host.id)),
        "restricted"
    );
    let project = cx.update(|cx| ProjectIdentity::capture(&workspace, cx))?;
    let project = cx.background_spawn(async move { project.verify() }).await?;
    ensure!(
        project.workspace != 0
            && !target
                .ssh_profile()
                .as_deref()
                .unwrap_or_default()
                .is_empty(),
        "restricted"
    );
    let pin = identity(&host, cx).await?.unwrap_or_default();
    let binding = Binding {
        host: host.id,
        configuration: host.session_id(),
        name: host.name.clone(),
        project,
        provider: target.ssh_profile().as_deref().unwrap_or_default().into(),
        pin,
        scope,
        expires: Utc::now().timestamp() + i64::try_from(days)? * 86400,
    };
    let lease = Lease {
        binding,
        persistent: false,
        once: false,
        remote_time: None,
    };
    let count = window.update(cx, |_, window, cx| {
        panel.update(cx, |state, cx| {
            ensure!(target.is_current(cx) && lease.current(state, cx), EXPIRED);
            if state.channel(host.id).is_some() {
                return Ok(None);
            }
            ensure!(!reuse_only, "stale");
            anyhow::Ok(Some(state.start_diagnostic_connection(
                host.clone(),
                lease.clone(),
                window,
                cx,
            )))
        })
    })??;
    if let Some(count) = count {
        let _guard = util::defer(move || count.set(count.get().saturating_sub(1)));
        while panel.read_with(cx, |state, _| state.pending.contains_key(&host.id)) {
            Tokio::spawn(cx, async {
                tokio::time::sleep(Duration::from_millis(50)).await
            })
            .await?;
        }
    }
    let pin = identity(&host, cx)
        .await?
        .context("Verify the SSH identity before granting access.")?;
    let expires = lease.binding.expires;
    panel
        .update(cx, |state, cx| {
            ensure!(
                target.is_current(cx)
                    && lease.current(state, cx)
                    && state.current_thread(cx) == Some(target.thread_id()),
                EXPIRED
            );
            ensure!(state.channel_matches(&host), "stale");
            let (_, session, _) = state
                .channel(host.id)
                .context("Verify the SSH identity before granting access.")?;
            ensure!(
                session.pin.as_ref() == Some(&pin)
                    && (lease.binding.pin.is_empty() || lease.binding.pin == pin),
                "stale"
            );
            state.revoke_agent(host.id, cx);
            persist(
                &registry,
                host.id,
                Some(Binding {
                    pin,
                    ..lease.binding
                }),
                cx,
            )
        })?
        .await?;
    panel.update(cx, |state, cx| {
        Audit {
            host: host.id,
            thread: target.thread_id(),
            call: Uuid::new_v4(),
            action: "SSH diagnostics",
        }
        .record_access(
            "Project authorization",
            target.provider(),
            &host,
            expires,
            cx,
        );
        state.success(t("Project diagnostics enabled"), cx)
    });
    Ok(())
}

impl ServerPanel {
    pub(super) fn diagnostic_range(&self, target: &Target, id: Uuid, cx: &App) -> Option<Range> {
        let owner = self.workspace.upgrade()?;
        self.registry
            .read(cx)
            .bindings
            .iter()
            .find(|binding| {
                binding.host == id
                    && binding.provider == target.ssh_profile().as_deref().unwrap_or_default()
                    && binding.project.current(&owner, cx)
            })
            .map(|binding| binding.scope.clone())
    }
}
