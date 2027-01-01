use super::{
    LanguageServerSeed, LanguageServerStartMode, LanguageServerState, LocalLspStore, LspStore,
    LspStoreEvent,
};
use crate::{
    Project, ProjectPath, Worktree, WorktreeId,
    java_runtime::{JDTLS, JdkRole, java_service_role, jdk_settings, resolve_jdk},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
use anyhow::{Context as _, Result, bail, ensure};
use collections::HashSet;
use futures::{FutureExt as _, StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task, WeakEntity};
use language::{Buffer, language_settings::AllLanguageSettings};
use lsp::{LanguageServerId, LanguageServerName, LanguageServerSelector};
use settings::{Settings as _, SettingsLocation};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::ResultExt as _;
use worktree::{Entry, File};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavaServerStatus {
    Starting,
    Failed,
    Running { java_home: Option<PathBuf> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaServerInfo {
    pub id: LanguageServerId,
    pub name: LanguageServerName,
    pub role: JdkRole,
    pub status: JavaServerStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JavaSupport {
    Missing,
    Disabled,
    Excluded,
    Stopped,
    Available,
}

pub(super) struct JavaStart {
    trust: WorktreeTrustVersion,
    pending: Option<std::sync::Weak<()>>,
}

impl LocalLspStore {
    pub(super) fn can_start_in_worktree(
        &self,
        tree: WorktreeId,
        name: &LanguageServerName,
        cx: &App,
    ) -> bool {
        if self.can_start_language_server(name) {
            return true;
        }
        if name != &JDTLS {
            return false;
        }
        self.java.user_starts.get(&tree).is_some_and(|start| {
            start
                .pending
                .as_ref()
                .is_none_or(|request| request.strong_count() > 0)
                && TrustedWorktrees::try_get_global(cx).and_then(|trusted| {
                    trusted
                        .read(cx)
                        .worktree_trust_version(&self.worktree_store, tree, cx)
                }) == Some(start.trust)
        })
    }

    fn java_support(&self, tree: WorktreeId, cx: &App) -> JavaSupport {
        let java = "Java".into();
        let location = SettingsLocation {
            worktree_id: tree,
            path: util::rel_path::RelPath::empty(),
        };
        let settings =
            AllLanguageSettings::get(Some(location), cx).language(Some(location), Some(&java), cx);
        if !settings.enable_language_server {
            return JavaSupport::Disabled;
        }

        // Apply the same allow/exclude list as ServerTree even before installation.
        // Evaluating a settings page must not instantiate an optional adapter.
        let adapter = self.languages.lsp_adapter(&java, &JDTLS);
        let servers = [JDTLS];
        let defaults = if adapter
            .as_ref()
            .is_some_and(|adapter| adapter.is_opt_in_for(&java))
        {
            &[][..]
        } else {
            &servers[..]
        };
        if !settings
            .customized_language_servers(defaults)
            .contains(&JDTLS)
        {
            return JavaSupport::Excluded;
        }
        if adapter.is_none()
            && !self.java_servers(tree).iter().any(|server| {
                server.role == JdkRole::Jdtls && server.status != JavaServerStatus::Failed
            })
        {
            return JavaSupport::Missing;
        }
        if !self.can_start_in_worktree(tree, &JDTLS, cx) {
            return JavaSupport::Stopped;
        }
        JavaSupport::Available
    }

    fn owns_pending_launch(&self, key: &LanguageServerSeed, id: LanguageServerId) -> bool {
        self.language_server_ids
            .get(key)
            .is_some_and(|instance| instance.id == id)
            && matches!(
                self.language_servers.get(&id),
                Some(LanguageServerState::Starting { .. })
            )
    }

    fn java_servers(&self, tree: WorktreeId) -> Vec<JavaServerInfo> {
        let mut servers = self
            .language_server_ids
            .iter()
            .filter_map(|(key, instance)| {
                if key.worktree_id != tree {
                    return None;
                }
                let role = java_service_role(&key.name)?;
                let status = match self.language_servers.get(&instance.id)? {
                    LanguageServerState::Failed => JavaServerStatus::Failed,
                    LanguageServerState::Starting { .. } => JavaServerStatus::Starting,
                    LanguageServerState::Running { server, .. } => JavaServerStatus::Running {
                        java_home: server
                            .binary()
                            .env
                            .as_ref()
                            .and_then(|environment| environment.get("JAVA_HOME"))
                            .map(PathBuf::from)
                            .filter(|home| home.is_absolute()),
                    },
                };
                Some(JavaServerInfo {
                    id: instance.id,
                    name: key.name.clone(),
                    role,
                    status,
                })
            })
            .collect::<Vec<_>>();
        servers.sort_by_key(|service| service.id);
        servers.dedup_by_key(|service| service.id);
        servers
    }
}

impl LspStore {
    pub(super) fn accept_pending_launch(
        &mut self,
        key: &LanguageServerSeed,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) -> bool {
        let shared = self.downstream_client.is_some();
        let Some(local) = self.as_local_mut() else {
            return false;
        };
        if !local.owns_pending_launch(key, id) {
            return false;
        }
        let Some(request) = local.java.pending_restarts.remove(&id) else {
            return true;
        };
        if !shared
            && request
                .upgrade()
                .is_some_and(|request| request.check_binding(local, cx).is_ok())
        {
            return true;
        }
        let ids = HashSet::from_iter([LanguageServerSelector::Id(id)]);
        self.stop_local_language_servers_for_buffers(&[], ids, cx)
            .1
            .detach();
        false
    }

    pub(super) fn record_launch_failure(
        &mut self,
        key: &LanguageServerSeed,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.accept_pending_launch(key, id, cx) {
            return false;
        }
        let Some(local) = self.as_local_mut() else {
            return false;
        };
        local
            .language_servers
            .insert(id, LanguageServerState::Failed);
        if let Some(role) = java_service_role(&key.name) {
            cx.emit(LspStoreEvent::JavaServerFailed {
                worktree_id: key.worktree_id,
                server_id: id,
                role,
            });
        }
        cx.notify();
        true
    }
}

struct Trigger {
    buffer: Entity<Buffer>,
    location: ProjectPath,
    entry: Entry,
}

pub(super) struct Reload {
    tree: WorktreeId,
    handle: WeakEntity<Worktree>,
    root: Arc<Path>,
    trust: WorktreeTrustVersion,
    role: JdkRole,
    launcher: Option<PathBuf>,
    names: HashSet<LanguageServerName>,
    original: HashSet<LanguageServerId>,
    lease: Arc<()>,
}

pub(super) fn startup_failed() -> &'static str {
    i18n::t("Java service startup failed. Check the selected JDK in Project Structure.")
}

fn restricted() -> &'static str {
    i18n::t("Java services require a trusted local project that is not shared.")
}

fn stale() -> &'static str {
    i18n::t("The project or its Java settings changed. Check the selected project and retry.")
}

fn no_java_source() -> &'static str {
    i18n::t("Open a Java source file in this project and try again.")
}

fn unavailable() -> &'static str {
    i18n::t("No matching Java language service is enabled for this project.")
}

impl Reload {
    fn new(project: &Project, tree: WorktreeId, role: JdkRole, cx: &mut App) -> Result<Self> {
        ensure!(
            matches!(role, JdkRole::Jdtls | JdkRole::Spring),
            "{}",
            unavailable()
        );
        let worktree = project.worktree_for_id(tree, cx).context(restricted())?;
        let root = worktree.read(cx).abs_path();
        let trust = TrustedWorktrees::try_get_global(cx)
            .and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
            })
            .context(restricted())?;
        let servers = project.java_servers(tree, cx);
        let original = servers
            .iter()
            .filter(|service| service.role == role)
            .map(|service| service.id)
            .collect();
        let mut names: HashSet<_> = servers
            .iter()
            .filter(|service| service.role == role)
            .map(|service| service.name.clone())
            .collect();
        if names.is_empty() {
            names.extend(
                project
                    .languages()
                    .all_lsp_adapters()
                    .into_iter()
                    .map(|adapter| adapter.name())
                    .filter(|name| java_service_role(name) == Some(role)),
            );
        }
        ensure!(!names.is_empty(), "{}", unavailable());
        let request = Self {
            tree,
            handle: worktree.downgrade(),
            trust,
            launcher: resolve_jdk(&jdk_settings(cx), &root, None, role, None).home,
            root,
            role,
            names,
            original,
            lease: Arc::new(()),
        };
        request.check(project, cx)?;
        project.lsp_store().update(cx, |store, _| {
            let local = store.as_local_mut().context(restricted())?;
            local
                .java
                .restarting
                .retain(|_, lease| lease.strong_count() > 0);
            let key = (tree, role.key());
            ensure!(
                !local.java.restarting.contains_key(&key),
                "{}",
                i18n::t("This Java service is already restarting.")
            );
            local
                .java
                .restarting
                .insert(key, Arc::downgrade(&request.lease));
            anyhow::Ok(())
        })?;
        Ok(request)
    }

    fn check(&self, project: &Project, cx: &App) -> Result<()> {
        ensure!(
            project.is_local() && !project.is_shared(),
            "{}",
            restricted()
        );
        let store = project.lsp_store();
        let local = store.read(cx).as_local().context(restricted())?;
        self.check_binding(local, cx)
    }

    fn check_binding(&self, local: &LocalLspStore, cx: &App) -> Result<()> {
        let tree = local
            .worktree_store
            .read(cx)
            .worktree_for_id(self.tree, cx)
            .context(stale())?;
        ensure!(tree.downgrade() == self.handle, "{}", stale());
        let tree = tree.read(cx);
        ensure!(
            tree.is_local()
                && tree.is_visible()
                && !tree.is_single_file()
                && tree.abs_path() == self.root
                && TrustedWorktrees::try_get_global(cx).and_then(|trust| trust
                    .read(cx)
                    .worktree_trust_version(&local.worktree_store, self.tree, cx))
                    == Some(self.trust),
            "{}",
            restricted()
        );
        ensure!(
            resolve_jdk(&jdk_settings(cx), &self.root, None, self.role, None).home == self.launcher,
            "{}",
            stale()
        );
        ensure!(
            self.names
                .iter()
                .all(|name| local.can_start_in_worktree(self.tree, name, cx))
                && (self.role != JdkRole::Jdtls
                    || local.java_support(self.tree, cx) == JavaSupport::Available),
            "{}",
            unavailable()
        );
        Ok(())
    }

    fn documents(&self, store: &LspStore, cx: &App) -> Vec<Entity<Buffer>> {
        let Some(local) = store.as_local() else {
            return Vec::new();
        };
        let buffers = store.buffer_store.read(cx);
        local
            .registered_buffers
            .keys()
            .filter_map(|id| {
                let handle = buffers.get(*id)?;
                let buffer = handle.read(cx);
                let file = File::from_dyn(buffer.file())?;
                if file.worktree_id(cx) != self.tree || file.is_private || !file.is_local {
                    return None;
                }
                let name = buffer.language()?.name();
                local
                    .languages
                    .lsp_adapters(&name)
                    .iter()
                    .any(|adapter| self.names.contains(&adapter.name))
                    .then_some(handle)
            })
            .collect()
    }

    async fn trigger(
        &self,
        project: &WeakEntity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<Option<Trigger>> {
        let initial_scan = project.read_with(cx, |project, cx| {
            self.check(project, cx)?;
            if !self.documents(project.lsp_store().read(cx), cx).is_empty() {
                return anyhow::Ok(None);
            }
            ensure!(self.role == JdkRole::Jdtls, "{}", no_java_source());
            let tree = self.handle.upgrade().context(stale())?;
            anyhow::Ok(Some(
                tree.read(cx)
                    .as_local()
                    .context(restricted())?
                    .scan_complete(),
            ))
        })??;
        let Some(initial_scan) = initial_scan else {
            return Ok(None);
        };
        initial_scan.await;
        let mut visited = collections::HashSet::default();
        let entry = loop {
            let input = project.read_with(cx, |project, cx| {
                self.check(project, cx)?;
                if !self.documents(project.lsp_store().read(cx), cx).is_empty() {
                    return Ok(None);
                }
                ensure!(self.role == JdkRole::Jdtls, "{}", no_java_source());
                let snapshot = self.handle.upgrade().context(stale())?.read(cx).snapshot();
                let access = crate::java_project::generated::Access::new(project, self.tree, cx)
                    .context(restricted())?;
                let generated = project
                    .generated_java_directories()
                    .map(Path::to_path_buf)
                    .collect::<Vec<_>>();
                anyhow::Ok(Some((snapshot, access, generated)))
            })??;
            let Some((snapshot, access, generated)) = input else {
                return Ok(None);
            };
            let root = self.root.clone();
            let (candidate, dirs) = cx
                .background_spawn(async move {
                    let visible = |entry: &Entry| {
                        if entry.is_private
                            || entry.is_hidden
                            || entry.is_ignored
                            || entry.is_external
                            || entry.is_fifo
                            || entry.canonical_path.is_some()
                        {
                            return false;
                        }
                        let absolute = root.join(entry.path.as_std_path());
                        access.allows(&absolute)
                            && !generated.iter().any(|path| absolute.starts_with(path))
                    };
                    if let Some(source) = snapshot
                        .files(false, 0)
                        .find(|entry| entry.path.extension() == Some("java") && visible(entry))
                    {
                        return (Some(source.clone()), Vec::new());
                    }
                    // Before the first import there is no JDT model to locate package roots.
                    // Prefer source subtrees and reveal only a bounded batch in the worktree.
                    let mut dirs = Vec::new();
                    if snapshot.deferred_scan_dir_count() > 0 {
                        for entry in snapshot
                            .entries(false, 0)
                            .filter(|e| e.kind.is_unloaded() && visible(e))
                        {
                            if entry.path.ancestors().any(|parent| {
                                matches!(
                                    parent.file_name(),
                                    Some("target" | "build" | "out" | "node_modules" | "vendor")
                                )
                            }) {
                                continue;
                            }
                            let source = entry
                                .path
                                .ancestors()
                                .any(|parent| parent.file_name() == Some("src"));
                            dirs.push((!source, entry.path.clone()));
                        }
                        dirs.sort_unstable();
                    }
                    (
                        None,
                        dirs.into_iter()
                            .take(16)
                            .map(|(_, path)| path)
                            .collect::<Vec<_>>(),
                    )
                })
                .await;
            if let Some(candidate) = candidate {
                break candidate;
            }
            ensure!(
                !dirs.is_empty()
                    && visited.len() + dirs.len() <= 1024
                    && dirs.iter().all(|path| visited.insert(path.clone())),
                "{}",
                no_java_source()
            );
            let mut refreshed = project.read_with(cx, |project, cx| {
                self.check(project, cx)?;
                let handle = self.handle.upgrade().context(stale())?;
                let tree = handle.read(cx);
                let access = crate::java_project::generated::Access::new(project, self.tree, cx)
                    .context(restricted())?;
                ensure!(
                    dirs.iter()
                        .all(|path| access.allows(&self.root.join(path.as_std_path()))),
                    "{}",
                    stale()
                );
                anyhow::Ok(
                    tree.as_local()
                        .context(restricted())?
                        .refresh_entries_for_paths(dirs),
                )
            })??;
            refreshed.next().await;
        };
        let location = ProjectPath {
            worktree_id: self.tree,
            path: entry.path.clone(),
        };
        let open = project.update(cx, |project, cx| {
            self.check(project, cx)?;
            let absolute = self.root.join(entry.path.as_std_path());
            ensure!(
                project.entry_for_path(&location, cx) == Some(&entry)
                    && !project.is_generated_java(&absolute)
                    && project.find_project_path(&absolute, cx).as_ref() == Some(&location),
                "{}",
                stale()
            );
            anyhow::Ok(project.open_buffer(location.clone(), cx))
        })??;
        let buffer = open.await?;
        Ok(Some(Trigger {
            buffer,
            location,
            entry,
        }))
    }

    fn stop(&self, project: &Project, cx: &mut App) -> Result<Task<()>> {
        self.check(project, cx)?;
        project.lsp_store().update(cx, |store, cx| {
            let local = store.as_local().context(restricted())?;
            let ids = local.java_servers(self.tree).into_iter()
                .filter(|service| service.role == self.role)
                .map(|service| service.id).collect::<HashSet<_>>();
            ensure!(ids == self.original, "{}", stale());
            // Invisible dependency trees may refer back to the same instance.
            let shared = local.language_server_ids.iter().any(|(key,instance)| {
                ids.contains(&instance.id) && key.worktree_id != self.tree
                    && project.worktree_for_id(key.worktree_id,cx)
                        .is_some_and(|tree|tree.read(cx).is_visible())
            });
            ensure!(
                !shared,
                "{}",
                i18n::t(
                    "This Java service is shared by multiple projects. Restart it from the language services menu."
                )
            );
            let selectors = ids.into_iter().map(LanguageServerSelector::Id).collect();
            let (_, stopped) = store.stop_local_language_servers_for_buffers(&[], selectors, cx);
            Ok(stopped)
        })
    }

    fn register(
        self: &Arc<Self>,
        store: &mut LspStore,
        trigger: Option<Trigger>,
        cx: &mut Context<LspStore>,
    ) -> Result<(
        HashSet<LanguageServerId>,
        Option<super::OpenLspBufferHandle>,
    )> {
        let documents = self.documents(store, cx);
        let temporary = if documents.is_empty() {
            let trigger = trigger.context(no_java_source())?;
            let file = File::from_dyn(trigger.buffer.read(cx).file()).context(stale())?;
            let tree = self.handle.upgrade().context(stale())?;
            ensure!(
                ProjectPath::from_file(file, cx) == trigger.location
                    && !file.is_private
                    && tree.read(cx).entry_for_path(&trigger.entry.path) == Some(&trigger.entry),
                "{}",
                stale()
            );
            let selectors = self.selectors(store.as_local().context(restricted())?);
            Some(store.register_buffer_with_language_servers(&trigger.buffer, selectors, cx))
        } else {
            let local = store.as_local_mut().context(restricted())?;
            for buffer in documents {
                let selectors = self.selectors(local);
                local.register_buffer_with_language_servers(
                    &buffer,
                    selectors,
                    LanguageServerStartMode::Automatic,
                    cx,
                );
            }
            None
        };
        let instances = store
            .as_local()
            .context(restricted())?
            .java_servers(self.tree);
        let ids = instances
            .into_iter()
            .filter(|service| service.role == self.role)
            .map(|service| service.id)
            .collect::<HashSet<_>>();
        ensure!(!ids.is_empty(), "{}", unavailable());
        let local = store.as_local_mut().context(restricted())?;
        for id in &ids {
            if matches!(
                local.language_servers.get(id),
                Some(LanguageServerState::Starting { .. })
            ) {
                local
                    .java
                    .pending_restarts
                    .insert(*id, Arc::downgrade(self));
            }
        }
        cx.notify();
        Ok((ids, temporary))
    }

    fn ready(
        &self,
        project: &Project,
        required: &HashSet<LanguageServerId>,
        cx: &App,
    ) -> Result<bool> {
        self.check(project, cx)?;
        let services = project.java_servers(self.tree, cx);
        let mut pending = false;
        for id in required {
            let service = services
                .iter()
                .find(|service| service.id == *id)
                .context(stale())?;
            match service.status {
                JavaServerStatus::Failed => bail!("{}", startup_failed()),
                JavaServerStatus::Starting => pending = true,
                JavaServerStatus::Running { .. } => {}
            }
        }
        Ok(!pending)
    }

    async fn restart(
        self: Arc<Self>,
        project: &WeakEntity<Project>,
        store: Entity<LspStore>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let trigger = self.trigger(project, cx).await?;
        let stopped = project.update(cx, |project, cx| self.stop(project, cx))??;
        stopped.await;
        let (sender, mut changes) = mpsc::unbounded();
        let trust = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context(restricted())?;
        let settings = sender.clone();
        let _settings = cx.update(|cx| {
            cx.observe_global::<settings::SettingsStore>(move |_| {
                settings.unbounded_send(()).log_err();
            })
        });
        let owner = sender.clone();
        let _owner = cx.subscribe(&project.upgrade().context(stale())?, move |_, event, _| {
            if matches!(
                event,
                crate::Event::Closed
                    | crate::Event::RemoteIdChanged(_)
                    | crate::Event::WorktreeRemoved(_)
            ) {
                owner.unbounded_send(()).log_err();
            }
        });
        let access = sender.clone();
        let _trust = cx.subscribe(&trust, move |_, event: &TrustedWorktreesEvent, _| {
            if matches!(event, TrustedWorktreesEvent::Restricted(..)) {
                access.unbounded_send(()).log_err();
            }
        });
        let _subscription = cx.subscribe(&store, move |_, event: &LspStoreEvent, _| {
            if matches!(
                event,
                LspStoreEvent::LanguageServerAdded(..)
                    | LspStoreEvent::LanguageServerRemoved(_)
                    | LspStoreEvent::JavaServerFailed { .. }
            ) {
                sender.unbounded_send(()).log_err();
            }
        });
        project.read_with(cx, |project, cx| self.check(project, cx))??;
        let (required, temporary) =
            store.update(cx, |store, cx| self.register(store, trigger, cx))?;
        let result = async {
            let timeout = cx
                .background_executor()
                .timer(Duration::from_secs(90))
                .fuse();
            futures::pin_mut!(timeout);
            while !project.read_with(cx, |project, cx| self.ready(project, &required, cx))?? {
                futures::select! {
                    _ = timeout => {
                        bail!("{}", i18n::t("Timed out waiting for the Java language service."))
                    }
                    update = changes.next().fuse() => {
                        update.context(stale())?;
                    }
                }
            }
            anyhow::Ok(())
        }
        .await;
        if result.is_err() {
            store.update(cx, |store, cx| {
                let Some(local) = store.as_local() else {
                    return;
                };
                let valid =
                    store.downstream_client.is_none() && self.check_binding(local, cx).is_ok();
                let abandoned = required
                    .iter()
                    .filter_map(|id| {
                        let state = local.language_servers.get(id)?;
                        // Keep a genuine startup failure visible so Check JDK can retry it.
                        (!valid || matches!(state, LanguageServerState::Starting { .. }))
                            .then_some(LanguageServerSelector::Id(*id))
                    })
                    .collect::<HashSet<_>>();
                if !abandoned.is_empty() {
                    store
                        .stop_local_language_servers_for_buffers(&[], abandoned, cx)
                        .1
                        .detach();
                }
            });
        }
        // Release observers run at the end of an App update. Without this
        // boundary a retry can count the bootstrap document as an open tab.
        cx.update(|_| drop(temporary));
        result
    }

    fn selectors(&self, local: &LocalLspStore) -> HashSet<LanguageServerSelector> {
        let mut selectors = self
            .names
            .iter()
            .cloned()
            .map(LanguageServerSelector::Name)
            .collect::<HashSet<_>>();
        // A later document can match a node initialized by the first document.
        selectors.extend(
            local
                .language_server_ids
                .iter()
                .filter_map(|(key, instance)| {
                    (key.worktree_id == self.tree && self.names.contains(&key.name))
                        .then_some(LanguageServerSelector::Id(instance.id))
                }),
        );
        selectors
    }
}

impl Project {
    fn can_use_java_services(&self, tree: WorktreeId, cx: &App) -> bool {
        self.is_local()
            && !self.is_shared()
            && self.worktree_for_id(tree, cx).is_some_and(|handle| {
                let folder = handle.read(cx);
                folder.is_local() && folder.is_visible() && !folder.is_single_file()
            })
            && TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&self.worktree_store(), tree, cx)
                    .is_some()
            })
    }

    pub fn java_support(&self, tree: WorktreeId, cx: &App) -> Option<JavaSupport> {
        if !self.can_use_java_services(tree, cx) {
            return None;
        }
        self.lsp_store()
            .read(cx)
            .as_local()
            .map(|local| local.java_support(tree, cx))
    }

    pub fn resume_java_language_server(
        &mut self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.java_support(tree, cx) != Some(JavaSupport::Stopped) {
            return Task::ready(Err(anyhow::anyhow!(stale())));
        }
        let Some(trust) = TrustedWorktrees::try_get_global(cx).and_then(|trusted| {
            trusted
                .read(cx)
                .worktree_trust_version(&self.worktree_store(), tree, cx)
        }) else {
            return Task::ready(Err(anyhow::anyhow!(restricted())));
        };
        let store = self.lsp_store();
        let request = Arc::new(());
        store.update(cx, |store, cx| {
            if let Some(local) = store.as_local_mut() {
                // A name-only override also starts JDT when a different root opens
                // its first file. The weak lease expires on failure or cancellation.
                local.java.user_starts.insert(
                    tree,
                    JavaStart {
                        trust,
                        pending: Some(Arc::downgrade(&request)),
                    },
                );
                cx.notify();
            }
        });
        let start = self.restart_java_language_server(tree, JdkRole::Jdtls, cx);
        cx.spawn(async move |_, cx| {
            start.await?;
            store.update(cx, |store, cx| {
                let local = store.as_local_mut().context(restricted())?;
                let current = local.java.user_starts.get_mut(&tree).context(stale())?;
                ensure!(
                    current
                        .pending
                        .as_ref()
                        .is_some_and(|id| id.ptr_eq(&Arc::downgrade(&request))),
                    "{}",
                    stale()
                );
                current.pending = None;
                cx.notify();
                Ok(())
            })
        })
    }

    pub fn java_servers(&self, tree: WorktreeId, cx: &App) -> Vec<JavaServerInfo> {
        if !self.can_use_java_services(tree, cx) {
            return Vec::new();
        }
        self.lsp_store()
            .read(cx)
            .as_local()
            .map(|local| local.java_servers(tree))
            .unwrap_or_default()
    }

    pub fn restart_java_language_server(
        &mut self,
        tree: WorktreeId,
        role: JdkRole,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let request = Reload::new(self, tree, role, cx).map(Arc::new);
        let store = self.lsp_store();
        cx.spawn(async move |project, cx| request?.restart(&project, store, cx).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trusted_worktrees::{self, PathTrust};
    use fs::FakeFs;
    use gpui::{BorrowAppContext as _, TestAppContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use lsp::{FakeLanguageServer, notification::DidOpenTextDocument};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    struct Fixture {
        project: Entity<Project>,
        tree: WorktreeId,
        neighbor: WorktreeId,
        servers: mpsc::UnboundedReceiver<FakeLanguageServer>,
    }

    async fn fixture(cx: &mut TestAppContext) -> Fixture {
        fixture_with_tree(
            json!({"pom.xml":"", "src":{"Order.java":"", "Customer.java":""}}),
            None,
            cx,
        )
        .await
    }
    async fn fixture_with_tree(
        files: serde_json::Value,
        depth: Option<u32>,
        cx: &mut TestAppContext,
    ) -> Fixture {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            if let Some(depth) = depth {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |s| {
                        s.project.worktree.file_scan_depth = Some(depth)
                    })
                });
            }
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let workspaces = [path!("/one"), path!("/two")];
        for root in workspaces {
            fs.insert_tree(root, files.clone()).await;
        }
        let project = Project::test_with_worktree_trust(fs, workspaces.map(Path::new), cx).await;
        let (trees, store, servers) = project.read_with(cx, |project, cx| {
            let trees = workspaces.map(|root| {
                project
                    .find_project_path(root, cx)
                    .expect("visible worktree")
                    .worktree_id
            });
            project.languages().add(Arc::new(Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )));
            let servers = project.languages().register_fake_lsp(
                "Java",
                FakeLspAdapter {
                    name: "jdtls",
                    capabilities: lsp::ServerCapabilities {
                        text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                            lsp::TextDocumentSyncKind::INCREMENTAL,
                        )),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            (trees, project.worktree_store(), servers)
        });
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        trees.into_iter().map(PathTrust::Worktree).collect(),
                        cx,
                    );
                })
        });
        cx.run_until_parked();
        let [tree, neighbor] = trees;
        Fixture {
            project,
            tree,
            neighbor,
            servers,
        }
    }

    async fn open(
        project: &Entity<Project>,
        file: &str,
        cx: &mut TestAppContext,
    ) -> (Entity<Buffer>, super::super::OpenLspBufferHandle) {
        project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(file, cx)
            })
            .await
            .expect("open")
    }

    #[gpui::test]
    async fn java_service_restart_rebinds_all_documents_only_in_the_requested_tree(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            project,
            tree,
            neighbor,
            mut servers,
        } = fixture(cx).await;
        let (order, _order) = open(&project, path!("/one/src/Order.java"), cx).await;
        let mut first = servers.next().await.expect("first");
        first.receive_notification::<DidOpenTextDocument>().await;
        let (customer, _customer) = open(&project, path!("/one/src/Customer.java"), cx).await;
        first.receive_notification::<DidOpenTextDocument>().await;
        let (other, _other) = open(&project, path!("/two/src/Order.java"), cx).await;
        let mut second = servers.next().await.expect("second");
        second.receive_notification::<DidOpenTextDocument>().await;
        let running = |tree, cx: &TestAppContext| {
            project.read_with(cx, |project, cx| {
                let servers = project.java_servers(tree, cx);
                let [service] = servers.as_slice() else {
                    panic!("one JDT instance expected")
                };
                assert!(matches!(service.status, JavaServerStatus::Running { .. }));
                service.id
            })
        };
        let old = running(tree, cx);
        let stable = running(neighbor, cx);
        let restart = |cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
            })
        };
        let repair = restart(cx);
        assert!(
            restart(cx).await.is_err(),
            "a second request must not stop the first"
        );
        repair.await.expect("selected restart");
        let new = running(tree, cx);
        assert_ne!(old, new);
        assert_eq!(running(neighbor, cx), stable);
        let mut active = servers.next().await.expect("selected service");
        let mut files = Vec::new();
        for _ in 0..2 {
            files.push(
                active
                    .receive_notification::<DidOpenTextDocument>()
                    .await
                    .text_document
                    .uri
                    .to_file_path()
                    .expect("file"),
            );
        }
        files.sort();
        assert_eq!(
            files,
            [
                PathBuf::from(path!("/one/src/Customer.java")),
                PathBuf::from(path!("/one/src/Order.java"))
            ]
        );
        project.read_with(cx, |project, cx| {
            let store = project.lsp_store().read(cx);
            assert!(store.language_server_for_id(old).is_none());
            assert!(
                store
                    .current_document_version(order.read(cx), new)
                    .is_some()
            );
            assert!(
                store
                    .current_document_version(customer.read(cx), new)
                    .is_some()
            );
            assert!(
                store
                    .current_document_version(other.read(cx), stable)
                    .is_some()
            );
            assert!(
                store
                    .current_document_version(other.read(cx), new)
                    .is_none()
            );
        });
        assert!(servers.try_recv().is_err());
    }

    #[gpui::test]
    async fn java_support_requires_the_actual_java_adapter_and_effective_settings(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            project,
            tree,
            neighbor,
            ..
        } = fixture(cx).await;
        let support = |id, cx: &TestAppContext| {
            project.read_with(cx, |project, cx| project.java_support(id, cx))
        };
        assert_eq!(support(tree, cx), Some(JavaSupport::Available));
        let registry = project.read_with(cx, |project, _| project.languages().clone());
        registry.remove_lsp_adapter(&"Java".into(), &JDTLS);
        registry.register_fake_lsp_adapter(
            "Other",
            FakeLspAdapter {
                name: "jdtls",
                ..Default::default()
            },
        );
        assert_eq!(support(tree, cx), Some(JavaSupport::Missing));
        set_java_settings(
            tree,
            Some(r#"{"languages":{"Java":{"enable_language_server":false}}}"#),
            cx,
        );
        assert_eq!(support(tree, cx), Some(JavaSupport::Disabled));
        assert_eq!(support(neighbor, cx), Some(JavaSupport::Missing));
        set_java_settings(
            tree,
            Some(r#"{"languages":{"Java":{"language_servers":["!jdtls","..."]}}}"#),
            cx,
        );
        assert_eq!(support(tree, cx), Some(JavaSupport::Excluded));
        registry.register_fake_lsp_adapter(
            "Java",
            FakeLspAdapter {
                name: "jdtls",
                ..Default::default()
            },
        );
        assert_eq!(support(tree, cx), Some(JavaSupport::Excluded));
        assert_eq!(support(neighbor, cx), Some(JavaSupport::Available));
        set_java_settings(
            tree,
            Some(r#"{"languages":{"Java":{"language_servers":["jdtls"]}}}"#),
            cx,
        );
        assert_eq!(support(tree, cx), Some(JavaSupport::Available));
    }

    #[gpui::test]
    async fn java_support_explicit_resume_only_restarts_jdt_in_one_root(cx: &mut TestAppContext) {
        let Fixture {
            project,
            tree,
            neighbor,
            mut servers,
        } = fixture(cx).await;
        let store = project.read_with(cx, |project, _| project.lsp_store());
        store.update(cx, |store, cx| store.stop_all_language_servers(cx));
        cx.run_until_parked();
        let resume = |cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project.resume_java_language_server(tree, cx)
            })
        };
        assert_eq!(
            project.read_with(cx, |project, cx| project.java_support(tree, cx)),
            Some(JavaSupport::Stopped)
        );
        set_java_settings(
            tree,
            Some(r#"{"languages":{"Java":{"enable_language_server":false}}}"#),
            cx,
        );
        assert!(resume(cx).await.is_err());
        set_java_settings(tree, None, cx);
        project
            .update(cx, |project, cx| {
                project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
            })
            .await
            .expect_err("normal reload respects stop");
        resume(cx).await.expect("explicit start");
        let mut launched = servers.next().await.expect("JDT");
        let opened = launched.receive_notification::<DidOpenTextDocument>().await;
        assert!(
            opened
                .text_document
                .uri
                .to_file_path()
                .expect("path")
                .starts_with(path!("/one/src"))
        );
        assert!(resume(cx).await.is_err(), "stale resume");
        let (_buffer, _handle) = open(&project, path!("/two/src/Order.java"), cx).await;
        cx.run_until_parked();
        assert_eq!(
            project.read_with(cx, |project, cx| project.java_support(neighbor, cx)),
            Some(JavaSupport::Stopped),
            "a late document in a different root"
        );
        project.read_with(cx, |project, cx| {
            assert_eq!(project.java_support(tree, cx), Some(JavaSupport::Available));
            assert!(project.java_servers(neighbor, cx).is_empty());
            let local = store.read(cx).as_local().expect("local");
            assert!(!local.can_start_language_server(&LanguageServerName::new_static("other")));
        });
    }

    #[gpui::test]
    async fn java_support_failed_start_does_not_leave_an_override(cx: &mut TestAppContext) {
        let Fixture { project, tree, .. } =
            fixture_with_tree(json!({"pom.xml":""}), None, cx).await;
        let store = project.read_with(cx, |project, _| project.lsp_store());
        store.update(cx, |store, cx| store.stop_all_language_servers(cx));
        let resume = |cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project.resume_java_language_server(tree, cx)
            })
        };
        drop(resume(cx));
        cx.run_until_parked();
        let support = |cx: &TestAppContext| {
            project.read_with(cx, |project, cx| project.java_support(tree, cx))
        };
        assert_eq!(support(cx), Some(JavaSupport::Stopped), "cancelled start");
        assert!(resume(cx).await.is_err());
        assert_eq!(
            support(cx),
            Some(JavaSupport::Stopped),
            "missing Java sources"
        );
    }

    #[gpui::test]
    async fn java_support_starts_from_pom_with_deferred_packages(cx: &mut TestAppContext) {
        let files = json!({
            "pom.xml":"",
            "module":{"pom.xml":"","src":{"main":{"java":{"acme":{"Order.java":""}}}}},
            "target":{"classes":{"Generated.java":""}}
        });
        let Fixture {
            project,
            tree,
            mut servers,
            ..
        } = fixture_with_tree(files, Some(2), cx).await;
        project.read_with(cx, |project, cx| {
            let worktree = project.worktree_for_id(tree, cx).expect("worktree");
            let snapshot = worktree.read(cx).snapshot();
            assert!(snapshot.deferred_scan_dir_count() > 0);
            assert!(
                snapshot
                    .files(false, 0)
                    .all(|file| file.path.extension() != Some("java"))
            );
        });
        project
            .update(cx, |project, cx| {
                project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
            })
            .await
            .expect("load from POM");
        let mut jdt = servers.next().await.expect("JDT");
        let document = jdt.receive_notification::<DidOpenTextDocument>().await;
        assert_eq!(
            document.text_document.uri.to_file_path().expect("source"),
            Path::new(path!("/one/module/src/main/java/acme/Order.java"))
        );
    }

    fn set_java_settings(tree: WorktreeId, data: Option<&str>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(
                            util::rel_path::RelPath::empty().into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        data,
                        cx,
                    )
                    .expect("Java worktree settings");
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn java_support_rejects_disabled_services_before_opening_documents(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            project,
            tree,
            neighbor,
            ..
        } = fixture(cx).await;
        let request = |id, cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                Reload::new(project, id, JdkRole::Jdtls, cx)
            })
        };
        for disabled in [
            r#"{"languages":{"Java":{"enable_language_server":false}}}"#,
            r#"{"languages":{"Java":{"language_servers":["!jdtls","..."]}}}"#,
            r#"{"languages":{"Java":{"language_servers":["another"]}}}"#,
        ] {
            set_java_settings(tree, Some(disabled), cx);
            assert!(request(tree, cx).is_err(), "disabled service accepted");
            assert!(
                request(neighbor, cx).is_ok(),
                "neighbor must remain available"
            );
        }
        set_java_settings(tree, None, cx);
        assert!(request(tree, cx).is_ok());
    }

    #[gpui::test]
    async fn java_service_restart_can_start_a_visible_root_before_opening_a_tab(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            project,
            tree,
            neighbor,
            mut servers,
        } = fixture(cx).await;
        project
            .update(cx, |project, cx| {
                project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
            })
            .await
            .expect("import from project structure");
        let mut first = servers.next().await.expect("JDT");
        let file = first
            .receive_notification::<DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .to_file_path()
            .expect("first source");
        assert!(file.starts_with(path!("/one/src")));
        let closed = first
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await;
        assert_eq!(
            closed
                .text_document
                .uri
                .to_file_path()
                .expect("closed source"),
            file
        );
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(project.java_servers(tree, cx).len(), 1);
            assert!(project.java_servers(neighbor, cx).is_empty());
            assert!(
                project
                    .lsp_store()
                    .read(cx)
                    .as_local()
                    .expect("local")
                    .registered_buffers
                    .is_empty()
            );
        });
    }

    #[gpui::test]
    async fn java_model_reload_ignores_local_reads_and_unrelated_events(cx: &mut TestAppContext) {
        enum ConfigurationUpdate {}
        impl lsp::notification::Notification for ConfigurationUpdate {
            type Params = serde_json::Value;
            const METHOD: &'static str = "java/projectConfigurationsUpdate";
        }
        enum ProjectEvent {}
        impl lsp::notification::Notification for ProjectEvent {
            type Params = serde_json::Value;
            const METHOD: &'static str = "language/eventNotification";
        }
        let Fixture {
            project,
            tree,
            mut servers,
            ..
        } = fixture(cx).await;
        let (_source, _document) = open(&project, path!("/one/src/Order.java"), cx).await;
        let mut server = servers.next().await.expect("JDT");
        server.receive_notification::<DidOpenTextDocument>().await;
        let root = Path::new(path!("/one"));
        let uri = url::Url::from_directory_path(root)
            .expect("directory URI")
            .to_string();
        let source = root.join("src");
        let directories = json!([uri]);
        let latency = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let delay = latency.clone();
        let _messages =
            server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(move |params, cx| {
                let timer = if params.command == "java.project.listSourcePaths" {
                    let seconds = delay.load(std::sync::atomic::Ordering::Relaxed);
                    (seconds > 0)
                        .then(|| cx.background_executor().timer(Duration::from_secs(seconds)))
                } else {
                    None
                };
                let value = match params.command.as_str() {
                    "java.project.getAll" => directories.clone(),
                    "java.project.listSourcePaths" => {
                        json!({"status":true,"data":[{"path":source,"projectName":"one"}]})
                    }
                    "java.project.getSettings" => json!({
                        "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                        "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":source}],
                    }),
                    command => panic!("unexpected JDT command {command}"),
                };
                async move {
                    if let Some(timer) = timer {
                        timer.await;
                    }
                    Ok(Some(value))
                }
            });
        let tick = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };
        tick(cx);
        let prepare = |cx: &TestAppContext| {
            project.read_with(cx, |project, cx| {
                project
                    .prepare_java_reload(tree, cx)
                    .expect("ready service")
            })
        };
        let stale = prepare(cx);
        project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
        tick(cx);
        assert!(
            project
                .update(cx, |project, cx| project.reload_java_model(stale, cx))
                .await
                .is_err()
        );
        let approval = prepare(cx);
        let pending = project.update(cx, |project, cx| project.reload_java_model(approval, cx));
        let notification = server.receive_notification::<ConfigurationUpdate>().await;
        assert_eq!(
            notification,
            json!({"identifiers":[{"uri":lsp::Uri::from_file_path(root.join("pom.xml")).expect("POM URI")}]})
        );
        tick(cx);
        tick(cx);
        assert!(!pending.is_ready(), "same response without a server event");
        server.notify::<ProjectEvent>(json!({"eventType":100,"data":format!("{uri}unrelated/")}));
        tick(cx);
        tick(cx);
        assert!(!pending.is_ready(), "unrelated classpath event");
        server.notify::<ProjectEvent>(json!({"eventType":100,"data":uri}));
        for _ in 0..8 {
            tick(cx);
            if pending.is_ready() {
                break;
            }
        }
        assert!(pending.is_ready(), "confirmed classpath was ignored");
        pending.await.expect("unchanged model confirmed");

        let approval = prepare(cx);
        latency.store(130, std::sync::atomic::Ordering::Relaxed);
        let pending = project.update(cx, |project, cx| project.reload_java_model(approval, cx));
        server.receive_notification::<ConfigurationUpdate>().await;
        tick(cx);
        latency.store(75, std::sync::atomic::Ordering::Relaxed);
        server.notify::<ProjectEvent>(json!({"eventType":100,"data":uri}));
        for _ in 0..110 {
            tick(cx);
        }
        assert!(!pending.is_ready());
        latency.store(100, std::sync::atomic::Ordering::Relaxed);
        server.notify::<ProjectEvent>(json!({"eventType":100,"data":uri}));
        for _ in 0..110 {
            tick(cx);
        }
        server.notify::<ProjectEvent>(json!({"eventType":100,"data":uri}));
        for _ in 0..150 {
            tick(cx);
        }
        assert!(pending.is_ready());
        assert!(pending.await.is_err());
        for _ in 0..80 {
            tick(cx);
        }
        project.read_with(cx, |project, _| {
            let state = project.java_project(tree).expect("project");
            assert!(matches!(
                state.status(),
                crate::java_project::JavaImportStatus::Failed(_)
            ));
            assert_eq!(state.import_progress(), None);
        });
    }

    #[gpui::test]
    async fn java_service_failure_reports_only_the_public_diagnostic(cx: &mut TestAppContext) {
        let Fixture { project, tree, .. } = fixture(cx).await;
        let (mut events, _subscription) = project.read_with(cx, |project, _| {
            project.languages().language_server_binary_statuses()
        });
        let mut servers = project.read_with(cx, |project, _| {
            project.languages().register_fake_lsp_server(
                crate::java_runtime::JDTLS,
                Default::default(),
                Some(Box::new(|server| {
                    server.set_request_handler::<lsp::request::Initialize, _, _>(|_, _| async {
                        anyhow::bail!("private-fixture-output")
                    });
                })),
            )
        });
        let request = project.update(cx, |project, cx| {
            project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
        });
        let _server = servers.next().await.expect("failed initialization");
        assert!(request.await.is_err());
        cx.run_until_parked();
        let mut reported = false;
        while let Ok((_, name, status)) = events.try_recv() {
            if name == crate::java_runtime::JDTLS
                && let language::BinaryStatus::Failed { error } = status
            {
                assert!(
                    !error.contains("private-fixture-output"),
                    "raw server failure was forwarded"
                );
                assert_eq!(
                    error,
                    i18n::t(
                        "Java service startup failed. Check the selected JDK in Project Structure."
                    )
                );
                reported = true;
            }
        }
        assert!(reported, "no binary failure reported");
    }

    #[gpui::test]
    async fn java_service_restriction_during_initialization_retires_only_the_pending_server(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            project,
            tree,
            neighbor,
            mut servers,
        } = fixture(cx).await;
        let (_other, _document) = open(&project, path!("/two/src/Order.java"), cx).await;
        let mut first = servers.next().await.expect("sibling");
        first.receive_notification::<DidOpenTextDocument>().await;
        let (release, gate) = async_channel::bounded::<()>(1);
        let (started, notification) = async_channel::bounded::<()>(1);
        let mut pending = project.read_with(cx, |project, _| {
            project.languages().register_fake_lsp_server(
                crate::java_runtime::JDTLS,
                Default::default(),
                Some(Box::new(move |server| {
                    let gate = gate.clone();
                    let started = started.clone();
                    server.set_request_handler::<lsp::request::Initialize, _, _>(move |_, _| {
                        let gate = gate.clone();
                        let started = started.clone();
                        async move {
                            started.send(()).await?;
                            assert!(
                                gate.recv().await.is_err(),
                                "initialization gate should close"
                            );
                            Ok(lsp::InitializeResult::default())
                        }
                    });
                })),
            )
        });
        let request = project.update(cx, |project, cx| {
            project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
        });
        let _server = pending.next().await.expect("initializing");
        notification.recv().await.expect("initialize request");
        let (store, id, stable) = project.read_with(cx, |project, cx| {
            let pending = project.java_servers(tree, cx);
            let pending = pending.first().expect("pending");
            assert_eq!(pending.status, JavaServerStatus::Starting);
            (
                project.worktree_store(),
                pending.id,
                project.java_servers(neighbor, cx),
            )
        });
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    let paths = [PathTrust::Worktree(tree)]
                        .into_iter()
                        .collect::<HashSet<_>>();
                    trust.restrict(store.downgrade(), paths.clone(), cx);
                    trust.trust(&store, paths, cx);
                });
        });
        assert!(request.await.is_err());
        release.close();
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(project.java_servers(neighbor, cx), stable);
            assert!(
                project
                    .lsp_store()
                    .read(cx)
                    .language_server_for_id(id)
                    .is_none()
            );
            assert!(
                !project
                    .java_servers(tree, cx)
                    .iter()
                    .any(|service| service.id == id)
            );
        });
    }

    #[gpui::test]
    async fn java_service_queued_restart_cannot_follow_a_new_trust_grant(cx: &mut TestAppContext) {
        let Fixture {
            project,
            tree,
            mut servers,
            ..
        } = fixture(cx).await;
        let pending = project.update(cx, |project, cx| {
            project.restart_java_language_server(tree, JdkRole::Jdtls, cx)
        });
        let store = project.read_with(cx, |project, _| project.worktree_store());
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                })
        });
        assert!(
            project
                .update(cx, |project, cx| project.restart_java_language_server(
                    tree,
                    JdkRole::Jdtls,
                    cx
                ))
                .await
                .is_err()
        );
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                })
        });
        assert!(pending.await.is_err());
        assert!(servers.try_recv().is_err());
        project.update(cx, |project, cx| {
            project
                .lsp_store()
                .update(cx, |store, cx| store.stop_all_language_servers(cx))
        });
        assert!(
            project
                .update(cx, |project, cx| project.restart_java_language_server(
                    tree,
                    JdkRole::Jdtls,
                    cx
                ))
                .await
                .is_err()
        );
        assert!(servers.try_recv().is_err());
    }
}
