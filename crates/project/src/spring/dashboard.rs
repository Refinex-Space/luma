mod build;
mod config;
mod monitor;
mod process;
mod selection;
pub use selection::BootTarget;
use selection::ServiceRoot;

use super::{SpringProject, SpringStatus};
use crate::{
    Project, WorktreeId,
    debugger::{
        java::BootRuntime,
        session::{Session, SessionQuirks, SessionStateEvent},
    },
    java_project::JavaProjectKind,
    java_runtime::{self, JdkInstallation, JdkRole},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    time::Duration,
};
use util::ResultExt as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum BootOrigin {
    Local,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BootKey {
    pub tree: WorktreeId,
    pub module: String,
    pub main: String,
    pub origin: BootOrigin,
    pub name: String,
}

impl BootKey {
    pub fn is_default(&self) -> bool {
        self.origin == BootOrigin::Local && self.main.rsplit('.').next() == Some(self.name.as_str())
    }

    pub fn local_copy(&self, name: String) -> Self {
        Self {
            origin: BootOrigin::Local,
            name,
            ..self.clone()
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    #[default]
    Java,
    Maven,
    Gradle,
}

/// Editing a dedicated field must preserve the order of the other JVM
/// and program arguments, including arguments after a positional separator.
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootOptionOrder {
    profiles: Option<usize>,
    port: Option<usize>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootConfig {
    pub mode: BootMode,
    pub jdk: Option<PathBuf>,
    pub profiles: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stop_on_entry: bool,
    #[serde(default)]
    pub order: BootOptionOrder,
    pub vm_args: Vec<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub port: Option<u16>,
    pub management_port: Option<u16>,
    pub health_path: String,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            mode: BootMode::Java,
            jdk: None,
            profiles: Vec::new(),
            env: BTreeMap::new(),
            stop_on_entry: false,
            order: BootOptionOrder::default(),
            vm_args: Vec::new(),
            args: Vec::new(),
            cwd: None,
            port: None,
            management_port: None,
            health_path: "/actuator/health".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Exited(i32),
    Failed,
}

impl BootState {
    pub fn active(&self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    Unchecked,
    Checking,
    Available(String),
    Denied(u16),
    Unavailable,
    Failed,
}

#[derive(Clone)]
pub struct BootApp {
    pub key: BootKey,
    pub source: PathBuf,
    pub line: u32,
    pub config: BootConfig,
    pub generation: u64,
    pub state: BootState,
    pub debug: bool,
    pub pid: Option<u32>,
    pub ports: Vec<u16>,
    pub health: Health,
    pub message: Option<String>,
    pub modes: Vec<BootMode>,
}

struct Instance {
    app: BootApp,
    target: BootTarget,
    restart: bool,
    logs: VecDeque<String>,
    cancel: async_channel::Sender<()>,
    reaped: async_channel::Receiver<()>,
    session: Option<Entity<Session>>,
    observed: Option<process::Identity>,
    health_request: Option<Task<()>>,
    debugger_failed: bool,
}

pub struct BootLogUpdate(pub BootKey);

impl gpui::EventEmitter<BootLogUpdate> for SpringDashboard {}

#[derive(Default)]
struct ServiceAccess {
    writes: std::sync::Arc<()>,
    // A stopped or superseded session can still have an open console tab.
    consoles: Vec<WeakEntity<Session>>,
}

impl ServiceAccess {
    fn track(&mut self, session: &Entity<Session>) {
        self.consoles.retain(|session| session.upgrade().is_some());
        self.consoles.push(session.downgrade());
    }

    fn revoke(&mut self, cx: &mut App) {
        for session in self.consoles.drain(..) {
            cx.defer(move |cx| {
                if let Some(session) = session.upgrade() {
                    session.update(cx, Session::revoke_workspace_access);
                }
            });
        }
    }
}

pub struct SpringDashboard {
    project: WeakEntity<Project>,
    roots: BTreeMap<WorktreeId, ServiceRoot>,
    access: BTreeMap<WorktreeId, ServiceAccess>,
    saved: BTreeMap<WorktreeId, config::Settings>,
    warnings: Vec<String>,
    jdks: java_runtime::JdkInventory,
    jdk_settings: std::sync::Arc<settings::JdkSettingsContent>,
    generation: u64,
    runs: BTreeMap<BootKey, Instance>,
    loading: Option<Task<()>>,
    blank: VecDeque<String>,
    closed: bool,
}

impl Project {
    pub fn spring_dashboard(&mut self, cx: &mut Context<Self>) -> Entity<SpringDashboard> {
        let project = cx.entity();
        let store = self.task_store().clone();
        self.spring_dashboard
            .get_or_insert_with(|| cx.new(|cx| SpringDashboard::new(project, store, cx)))
            .clone()
    }
}

fn available(slot: &SpringProject) -> bool {
    matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete) && slot.serving()
}

impl SpringDashboard {
    fn new(
        project: Entity<Project>,
        store: Entity<crate::task_store::TaskStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&project, |this, _, cx| this.sync(cx)).detach();
        cx.observe_global::<settings::SettingsStore>(|this, cx| {
            let next = java_runtime::jdk_settings(cx);
            if *this.jdk_settings == next {
                return;
            }
            let rescan = !java_runtime::same_jdk_inventory(&this.jdk_settings, &next);
            this.jdk_settings = std::sync::Arc::new(next);
            if rescan && !this.roots.is_empty() {
                this.refresh(cx);
            } else {
                cx.notify();
            }
        })
        .detach();
        if let Some(inventory) = store.read(cx).task_inventory().cloned() {
            cx.observe(&inventory, |_, _, cx| cx.notify()).detach();
        }
        cx.subscribe(&project, |this, _, event, cx| match event {
            crate::Event::Closed => {
                this.closed = true;
                this.sync(cx);
            }
            crate::Event::WorktreeRemoved(_)
            | crate::Event::RemoteIdChanged(_)
            | crate::Event::WorktreeAdded(_) => this.sync(cx),
            _ => {}
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                let (store, _) = match event {
                    TrustedWorktreesEvent::Restricted(store, paths)
                    | TrustedWorktreesEvent::Trusted(store, paths) => (store, paths),
                };
                if this
                    .project
                    .upgrade()
                    .is_some_and(|project| *store == project.read(cx).worktree_store().downgrade())
                {
                    this.sync(cx);
                }
            })
            .detach();
        }
        cx.on_release(|this, cx| {
            this.cancel_all();
            for access in this.access.values_mut() {
                access.revoke(cx);
            }
        })
        .detach();
        cx.on_app_quit(|this, cx| {
            this.cancel_all();
            let jobs = this
                .runs
                .values()
                .map(|run| run.reaped.clone())
                .collect::<Vec<_>>();
            let executor = cx.background_executor().clone();
            async move {
                let wait = async {
                    for job in jobs {
                        if job.recv().await.is_ok() {
                            log::debug!("Spring Boot process ended");
                        }
                    }
                };
                futures::future::select(
                    Box::pin(wait),
                    Box::pin(executor.timer(Duration::from_secs(6))),
                )
                .await;
            }
        })
        .detach();
        let dashboard = cx.weak_entity();
        cx.defer(move |cx| {
            dashboard.update(cx, |this, cx| this.refresh(cx)).log_err();
        });
        Self {
            project: project.downgrade(),
            roots: Default::default(),
            access: Default::default(),
            saved: Default::default(),
            warnings: Vec::new(),
            jdks: java_runtime::JdkInventory::default(),
            jdk_settings: std::sync::Arc::new(java_runtime::jdk_settings(cx)),
            generation: 0,
            runs: Default::default(),
            loading: None,
            blank: Default::default(),
            closed: false,
        }
    }

    fn cancel_all(&mut self) {
        for run in self.runs.values_mut() {
            run.cancel.close();
            run.health_request = None;
        }
    }

    fn trusted_roots(&self, cx: &mut App) -> BTreeMap<WorktreeId, ServiceRoot> {
        let Some(owner) = self.project.upgrade() else {
            return BTreeMap::new();
        };
        let project = owner.read(cx);
        if self.closed || !project.is_local() || project.is_shared() || project.is_read_only(cx) {
            return BTreeMap::new();
        }
        let Some(trust) = TrustedWorktrees::try_get_global(cx) else {
            return BTreeMap::new();
        };
        let store = project.worktree_store();
        let trees = project
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                (tree.is_local() && !tree.is_single_file())
                    .then(|| (tree.id(), tree.abs_path().to_path_buf()))
            })
            .collect::<Vec<_>>();
        trust.update(cx, |trust, cx| {
            let restricted = trees
                .iter()
                .filter(|(id, _)| !trust.can_trust(&store, *id, cx))
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>();
            trees
                .into_iter()
                .filter(|(_, root)| !restricted.iter().any(|other| other.starts_with(root)))
                .filter_map(|(tree, path)| {
                    let grant = trust.worktree_trust_version(&store, tree, cx)?;
                    Some((tree, ServiceRoot { path, grant }))
                })
                .collect()
        })
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.roots != self.trusted_roots(cx) {
            self.refresh(cx)
        }
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let previous = std::mem::take(&mut self.roots);
        self.roots = self.trusted_roots(cx);
        let roots = self.roots.clone();
        // A re-grant at the same path must not revive an earlier write that
        // was waiting behind another window or flushing a temporary file.
        self.access.retain(|tree, access| {
            if roots.contains_key(tree) && previous.get(tree) == roots.get(tree) {
                true
            } else {
                access.revoke(cx);
                false
            }
        });
        for tree in roots.keys() {
            self.access.entry(*tree).or_default();
        }
        self.runs.retain(|key, run| {
            if roots.get(&key.tree) == Some(&run.target.owner) {
                return true;
            }
            run.cancel.close();
            if let Some(session) = run.session.take() {
                cx.defer(move |cx| {
                    session
                        .update(cx, |session, cx| session.shutdown(cx))
                        .detach()
                });
            }
            false
        });
        self.saved
            .retain(|tree, _| roots.contains_key(tree) && roots.get(tree) == previous.get(tree));
        self.warnings.clear();
        self.loading = None;
        cx.notify();
        if roots.is_empty() {
            self.jdks = java_runtime::JdkInventory::default();
            return;
        }
        let Some(owner) = self.project.upgrade() else {
            return;
        };
        let excluded = owner.read(cx).local_java_roots(cx);
        let settings = self.jdk_settings.clone();
        let task = cx.background_spawn(async move {
            let inventory = java_runtime::scan_jdks(&settings, &excluded);
            let directory = storage();
            let entries = roots
                .into_iter()
                .map(|(tree, root)| (tree, config::load(&directory, tree, &root.path, &excluded)))
                .collect::<Vec<_>>();
            (inventory, entries)
        });
        self.loading = Some(cx.spawn(async move |this, cx| {
            let (jdks, entries) = task.await;
            this.update(cx, |this, cx| {
                this.jdks = jdks;
                for (tree, result) in entries {
                    match result {
                        Ok(loaded) => {
                            if let Some(old) = this.saved.get(&tree)
                                && old.fingerprint == loaded.fingerprint
                            {
                                continue;
                            }
                            this.saved.insert(tree, loaded);
                        }
                        Err(error) => {
                            this.saved.remove(&tree);
                            this.warnings.push(error.to_string());
                        }
                    }
                }
                this.loading = None;
                cx.notify();
            })
            .log_err();
        }));
    }

    pub fn saved(&self, key: &BootKey) -> bool {
        self.saved
            .get(&key.tree)
            .is_some_and(|settings| settings.entries.contains_key(key))
    }
    pub fn loading(&self) -> bool {
        self.loading.is_some()
    }
    pub fn active_run(&self, key: &BootKey) -> Option<&BootApp> {
        self.runs
            .get(key)
            .map(|run| &run.app)
            .filter(|app| app.state.active())
    }

    pub fn debug_run(&self, session: &Entity<Session>) -> Option<&BootApp> {
        self.runs
            .values()
            .find(|run| run.session.as_ref() == Some(session) && run.app.state.active())
            .map(|run| &run.app)
    }

    pub fn activity(&self) -> Option<&BootState> {
        self.runs
            .values()
            .max_by_key(|run| (run.app.state.active(), run.app.generation))
            .map(|run| &run.app.state)
    }

    pub fn jdks(&self) -> &[JdkInstallation] {
        &self.jdks.installations
    }
    pub fn logs(&self, key: &BootKey) -> &VecDeque<String> {
        self.runs
            .get(key)
            .map(|run| &run.logs)
            .unwrap_or(&self.blank)
    }

    pub fn notes(&self, cx: &App) -> Vec<String> {
        let mut notes = self.warnings.clone();
        let Some(owner) = self.project.upgrade() else {
            return notes;
        };
        let project = owner.read(cx);
        if self.roots.is_empty() || project.is_shared() {
            notes.push("Open a trusted, unshared local worktree".into());
        } else if self.loading.is_some() {
            notes.push("Loading…".into());
        }
        for tree in self.roots.keys() {
            let message = match project.spring_project(*tree).map(|slot| &slot.status) {
                None => "Open a Java file and wait for JDT LS to import the project",
                Some(SpringStatus::NoSpring) => continue,
                Some(SpringStatus::NotConfigured) => "Select a Spring Tools language server JAR",
                Some(SpringStatus::Failed(message)) => message,
                Some(SpringStatus::Ready) => continue,
                Some(SpringStatus::Incomplete) => "Spring Boot discovery is incomplete",
                _ => "Waiting for Spring Tools…",
            };
            if !notes.iter().any(|note| note == message) {
                notes.push(message.to_owned());
            }
        }
        notes
    }

    fn declarations(&self, cx: &App) -> BTreeMap<BootKey, BootApp> {
        let Some(owner) = self.project.upgrade() else {
            return BTreeMap::new();
        };
        let project = owner.read(cx);
        if self.closed || project.is_shared() || !project.is_local() {
            return BTreeMap::new();
        }
        let mut apps = BTreeMap::new();

        for tree in self.roots.keys().copied() {
            let Some(slot) = project.spring_project(tree).filter(|slot| available(slot)) else {
                continue;
            };
            let configurations = self.project_configurations(tree, project, cx);
            for main in &slot.main_classes {
                let Some(module) = slot
                    .module(&main.location.path)
                    .filter(|module| module.boot && module.name == main.module)
                else {
                    continue;
                };
                let Some(owner) = slot.snapshot.module(&module.directory) else {
                    continue;
                };
                let mut modes = vec![BootMode::Java];
                match owner.kind {
                    JavaProjectKind::Maven => modes.push(BootMode::Maven),
                    JavaProjectKind::Gradle => modes.push(BootMode::Gradle),
                    _ => {}
                }
                let key = BootKey {
                    tree,
                    origin: BootOrigin::Local,
                    module: main.module.clone(),
                    main: main.ty.clone(),
                    name: main.ty.rsplit('.').next().unwrap_or(&main.ty).to_owned(),
                };
                let app = BootApp {
                    key: key.clone(),
                    source: main.location.path.clone(),
                    line: main.location.range.start.line.saturating_add(1),
                    config: Default::default(),
                    generation: 0,
                    state: BootState::Stopped,
                    debug: false,
                    pid: None,
                    ports: Vec::new(),
                    health: Health::Unchecked,
                    message: None,
                    modes,
                };
                apps.insert(key.clone(), app.clone());
                for scenario in &configurations {
                    if let Some(config) =
                        self.project_configuration(scenario, &slot.snapshot, owner, &key.main, cx)
                    {
                        let key = BootKey {
                            origin: BootOrigin::Project,
                            name: scenario.label.to_string(),
                            ..key.clone()
                        };
                        apps.insert(
                            key.clone(),
                            BootApp {
                                key,
                                config,
                                ..app.clone()
                            },
                        );
                    }
                }
                if let Some(settings) = self.saved.get(&tree) {
                    for (saved, config) in &settings.entries {
                        if key.module == saved.module && key.main == saved.main {
                            let message = settings.required.get(saved).map(|names| {
                                format!("Enter session values for {}", names.join(", "))
                            });
                            apps.insert(
                                saved.clone(),
                                BootApp {
                                    key: saved.clone(),
                                    config: config.clone(),
                                    message,
                                    ..app.clone()
                                },
                            );
                        }
                    }
                }
            }
        }
        apps
    }

    pub fn apps(&self, cx: &App) -> Vec<BootApp> {
        let mut apps = self.declarations(cx);
        for (key, run) in &self.runs {
            if run.app.state.active() || apps.contains_key(key) {
                let mut app = run.app.clone();
                if !app.state.active()
                    && let Some(saved) = apps.get(key)
                {
                    app.config = saved.config.clone();
                    app.source = saved.source.clone();
                    app.line = saved.line;
                    app.modes = saved.modes.clone();
                    if app.message.is_none() {
                        app.message = saved.message.clone();
                    }
                }
                apps.insert(key.clone(), app);
            }
        }
        apps.into_values().collect()
    }

    fn authorize(&self, key: &BootKey, cx: &mut App) -> Result<Entity<Project>> {
        ensure!(
            !self.closed
                && self
                    .roots
                    .get(&key.tree)
                    .is_some_and(|root| self.trusted_roots(cx).get(&key.tree) == Some(root)),
            "Spring Boot worktree is no longer trusted"
        );
        let owner = self.project.upgrade().context("Project closed")?;
        let project = owner.read(cx);
        let slot = project
            .spring_project(key.tree)
            .filter(|slot| available(slot))
            .context("Wait for Spring Tools to finish indexing")?;
        let jdt = slot.jdt;
        ensure!(
            slot.main_classes
                .iter()
                .any(|entry| entry.module == key.module && entry.ty == key.main),
            "Spring Boot application changed"
        );
        owner.update(cx, |project, cx| project.require_spring_access(jdt, cx))?;
        Ok(owner)
    }

    pub fn save(
        &mut self,
        key: &BootKey,
        name: String,
        config: BootConfig,
        cx: &mut Context<Self>,
    ) -> Task<Result<BootKey>> {
        self.write(key, name, Some(config), cx)
    }

    pub fn remove(&mut self, key: &BootKey, cx: &mut Context<Self>) -> Task<Result<()>> {
        let task = self.write(key, key.name.clone(), None, cx);
        cx.spawn(async move |_, _| task.await.map(|_| ()))
    }

    fn write(
        &self,
        key: &BootKey,
        name: String,
        config: Option<BootConfig>,
        cx: &mut Context<Self>,
    ) -> Task<Result<BootKey>> {
        let changed = i18n::t("The Spring Boot launch changed. Check the service and try again.");
        let Some(definition) = self
            .declarations(cx)
            .get(key)
            .and_then(|app| self.target(app, cx))
        else {
            return Task::ready(Err(anyhow::anyhow!(changed)));
        };
        let Some(grant) = self
            .access
            .get(&key.tree)
            .map(|access| std::sync::Arc::downgrade(&access.writes))
        else {
            return Task::ready(Err(anyhow::anyhow!(changed)));
        };
        let expected = self
            .saved
            .get(&key.tree)
            .and_then(|settings| settings.fingerprint);
        let generation = self.runs.get(key).map(|run| run.app.generation);
        let original = key.clone();
        if original.origin == BootOrigin::Project && (config.is_none() || name == original.name) {
            return Task::ready(Err(anyhow::anyhow!(i18n::t(
                "Change the name to save a copy"
            ))));
        }
        let target = original.local_copy(name);
        cx.spawn(async move |this, cx| {
            let (mut next, root, excluded) = this.update(cx, |this, cx| {
                let owner = this.authorize(&original, cx)?;
                ensure!(
                    this.is_current(&definition, cx)
                        && grant.strong_count() > 0
                        && this
                            .saved
                            .get(&original.tree)
                            .and_then(|settings| settings.fingerprint)
                            == expected
                        && this.runs.get(&original).map(|run| run.app.generation) == generation,
                    "{changed}"
                );
                ensure!(this.loading.is_none(), "Wait for dashboard settings");
                ensure!(
                    config::valid_name(&target.name),
                    "Enter a unique local configuration name"
                );
                ensure!(
                    !this
                        .runs
                        .get(&target)
                        .is_some_and(|run| run.app.state.active()),
                    "Stop the service before changing its configuration"
                );
                let mut next = this
                    .saved
                    .get(&target.tree)
                    .context("Spring Boot settings unavailable")?
                    .clone();
                if let Some(config) = config {
                    config::validate(&config, &target.main)?;
                    ensure!(
                        original == target || !this.apps(cx).iter().any(|app| app.key == target),
                        "This run configuration already exists"
                    );
                    next.replace(&original, &target, config);
                } else {
                    ensure!(
                        next.entries.remove(&target).is_some(),
                        "The automatic configuration cannot be removed"
                    );
                }
                if !next.entries.contains_key(&target) {
                    next.required.remove(&target);
                }
                let root = this
                    .roots
                    .get(&target.tree)
                    .context("Worktree closed")?
                    .path
                    .clone();
                anyhow::Ok((next, root, owner.read(cx).local_java_roots(cx)))
            })??;
            let bytes = next.serialize()?;
            let old = next.fingerprint;
            let fingerprint = cx
                .background_spawn(async move {
                    config::publish(&storage(), &root, &excluded, old, &bytes, || {
                        grant.strong_count() > 0
                    })
                })
                .await?;
            next.fingerprint = Some(fingerprint);
            this.update(cx, |this, cx| {
                this.authorize(&target, cx)?;
                if !this.is_current(&definition, cx)
                    || this
                        .saved
                        .get(&original.tree)
                        .and_then(|settings| settings.fingerprint)
                        != expected
                    || this.runs.get(&original).map(|run| run.app.generation) != generation
                {
                    this.refresh(cx);
                    anyhow::bail!("{changed}");
                }
                this.saved.insert(target.tree, next);
                if !this
                    .runs
                    .get(&target)
                    .is_some_and(|run| run.app.state.active())
                {
                    this.runs.remove(&target);
                }
                cx.notify();
                Ok(target)
            })?
        })
    }
}

fn storage() -> PathBuf {
    paths::config_dir().join("spring-boot")
}

struct Launch {
    root: PathBuf,
    module: PathBuf,
    main: String,
    java: PathBuf,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    vm_args: Vec<String>,
    args: Vec<String>,
}

struct Inputs {
    root: PathBuf,
    module: PathBuf,
    excluded: Vec<PathBuf>,
    home: PathBuf,
    level: Option<u32>,
    source: PathBuf,
    main: String,
    config: BootConfig,
}

impl Inputs {
    fn resolve(self, marker: &str) -> Result<Launch> {
        let root = self.root.canonicalize()?;
        let cwd = self
            .config
            .cwd
            .as_ref()
            .map(|path| root.join(path))
            .unwrap_or_else(|| self.module.clone());
        let cwd = cwd
            .canonicalize()
            .context("Spring Boot working directory not found")?;
        let module = self.module.canonicalize()?;
        let source = self.source.canonicalize()?;
        ensure!(
            module.starts_with(&root)
                && source.starts_with(&module)
                && source.is_file()
                && cwd.is_dir()
                && cwd.starts_with(&root),
            "Invalid Spring Boot source or working directory"
        );
        for nested in &self.excluded {
            let nested = nested.canonicalize()?;
            if nested != root && nested.starts_with(&root) {
                ensure!(
                    !cwd.starts_with(&nested)
                        && !source.starts_with(&nested)
                        && !module.starts_with(&nested),
                    "Spring Boot paths belong to another worktree"
                );
            }
        }
        let jdk = java_runtime::inspect_jdk(&self.home, &self.excluded)?;
        java_runtime::check_compatibility(&jdk, JdkRole::Run, self.level)?;
        let mut config = config::expand(&self.config)?;
        config::validate(&config, &self.main)?;
        config.restore_arguments();
        config.vm_args.push(marker.to_owned());
        if let Some(port) = config.port {
            if port != 0
                && let Err(error) =
                    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                && error.kind() == std::io::ErrorKind::AddrInUse
            {
                anyhow::bail!("Port {port} is already in use");
            }
        }
        Ok(Launch {
            root,
            module,
            main: self.main,
            java: jdk
                .home
                .join(format!("bin/java{}", std::env::consts::EXE_SUFFIX)),
            cwd,
            env: config.env,
            vm_args: config.vm_args,
            args: config.args,
        })
    }
}

impl Launch {
    fn direct(
        &self,
        paths: Vec<std::ffi::OsString>,
        jdwp: Option<&str>,
    ) -> Result<build::BuildCommand> {
        let mut command = util::command::new_std_command(&self.java);
        command.current_dir(&self.cwd).envs(&self.env);
        for key in [
            "JAVA_TOOL_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "_JAVA_OPTIONS",
            "CLASSPATH",
        ] {
            command.env_remove(key);
        }
        let bin = self.java.parent().context("Missing Java bin directory")?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        command
            .env("JAVA_HOME", bin.parent().context("Missing JDK home")?)
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path)),
                )?,
            )
            .args(jdwp)
            .args(&self.vm_args)
            .args(paths)
            .args(&self.args);
        Ok(build::BuildCommand {
            command,
            guard: None,
        })
    }
}

struct Request {
    inputs: Inputs,
    java: BootRuntime,
    builder: Option<build::Builder>,
    revision: u64,
    debug: Option<Entity<Session>>,
    key: BootKey,
    generation: u64,
    cancel: async_channel::Sender<()>,
    reaped: async_channel::Receiver<()>,
}

impl SpringDashboard {
    pub fn start(
        &mut self,
        key: &BootKey,
        config: BootConfig,
        debug: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<Entity<Session>>> {
        let owner = self.authorize(key, cx)?;
        let mut app = self
            .apps(cx)
            .into_iter()
            .find(|app| &app.key == key)
            .context("Unknown Spring Boot application")?;
        let target = self
            .target(&app, cx)
            .context("Spring Boot application changed")?;
        ensure!(!self.loading(), "Wait for dashboard settings");
        ensure!(
            !app.state.active(),
            "Spring Boot application is already active"
        );
        ensure!(
            app.modes.contains(&config.mode),
            "This build tool does not own the module"
        );
        config::validate(&config, &key.main)?;
        if let Some(required) = self
            .saved
            .get(&key.tree)
            .and_then(|settings| settings.required.get(key))
        {
            ensure!(
                required
                    .iter()
                    .all(|name| config.env.get(name).is_some_and(|value| !value.is_empty())),
                "Enter the session environment values before launching"
            );
        }
        let (inputs, java, builder, revision) = owner.update(cx, |project, cx| {
            let slot = project
                .spring_project(key.tree)
                .context("Spring project closed")?;
            ensure!(
                !slot.has_unsaved_changes(cx)
                    && !project.buffer_store().read(cx).buffers().any(|buffer| {
                        let buffer = buffer.read(cx);
                        buffer.is_dirty()
                            && buffer
                                .file()
                                .is_some_and(|file| file.worktree_id(cx) == key.tree)
                    }),
                "Save changes before starting Spring Boot"
            );
            let root = slot.snapshot.root.to_path_buf();
            let revision = slot.revision;
            let source = app.source.clone();
            let module = slot
                .module(&source)
                .filter(|module| {
                    module.boot
                        && module.name == key.module
                        && !module
                            .issues
                            .contains(&super::SpringClasspathIssue::UnsafePath)
                })
                .context("Spring Boot module changed")?
                .directory
                .clone();
            let model = slot
                .snapshot
                .module(&module)
                .context("Missing Java module")?;
            let selection = crate::debugger::java::run_jdk_selection(
                &slot.snapshot,
                model,
                &java_runtime::jdk_settings(cx),
                &key.name,
            );
            let home = config
                .jdk
                .clone()
                .or(selection.home)
                .context("Select a Spring Boot runtime JDK")?;
            let level = selection.language_level;
            let inputs = Inputs {
                root,
                module: module.clone(),
                main: key.main.clone(),
                source: source.clone(),
                home,
                level,
                excluded: project.local_java_roots(cx),
                config: config.clone(),
            };
            let java = BootRuntime::new(
                project,
                key.tree,
                &key.module,
                &key.main,
                &source,
                debug,
                cx,
            )?;
            let builder = if config.mode == BootMode::Java {
                None
            } else {
                Some(build::Builder::new(
                    project,
                    key.tree,
                    &module,
                    config.mode,
                    cx,
                )?)
            };
            anyhow::Ok((inputs, java, builder, revision))
        })?;
        self.generation += 1;
        let generation = self.generation;
        let (cancel, stop) = async_channel::bounded(1);
        let (complete, reaped) = async_channel::bounded(1);
        let access = self
            .access
            .get_mut(&key.tree)
            .context("Spring Boot project closed")?;
        let session = debug.then(|| {
            let store = owner.read(cx).dap_store();
            let session = store.update(cx, |store, cx| {
                store.new_session(
                    Some(key.name.clone().into()),
                    dap::JAVA_JDT.into(),
                    task::TaskContext::default().into(),
                    None,
                    SessionQuirks::default(),
                    cx,
                )
            });
            access.track(&session);
            let cancel = cancel.clone();
            cx.subscribe(&session, move |_, _, event: &SessionStateEvent, _| {
                if matches!(event, SessionStateEvent::Shutdown(_)) {
                    cancel.close();
                }
            })
            .detach();
            session
        });
        app.generation = generation;
        app.config = config;
        app.state = BootState::Starting;
        app.debug = debug;
        app.health = Health::Unchecked;
        app.message = None;
        app.ports.clear();
        app.pid = None;
        self.runs.insert(
            key.clone(),
            Instance {
                app,
                target,
                restart: false,
                logs: VecDeque::new(),
                cancel: cancel.clone(),
                reaped: reaped.clone(),
                session: session.clone(),
                observed: None,
                health_request: None,
                debugger_failed: false,
            },
        );
        cx.notify();
        let request = Request {
            inputs,
            java,
            builder,
            revision,
            debug: session.clone(),
            key: key.clone(),
            generation,
            cancel,
            reaped,
        };
        let key = key.clone();
        let debug_session = session.clone();
        cx.spawn(async move |this, cx| {
            let result = request.execute(&this, stop, cx).await;
            complete.close();
            if let Some(dashboard) = this.upgrade() {
                dashboard.update(cx, |dashboard, cx| {
                    if let Some(run) = dashboard
                        .runs
                        .get_mut(&key)
                        .filter(|run| run.app.generation == generation)
                    {
                        run.finish(result);
                        cx.notify();
                    }
                });
            }
            if let Some(session) = debug_session {
                session.update(cx, |session, cx| session.shutdown(cx)).await;
            }
        })
        .detach();
        Ok(session)
    }

    pub fn stop(&mut self, key: &BootKey, cx: &mut Context<Self>) {
        if let Some(run) = self.runs.get_mut(key).filter(|run| run.app.state.active()) {
            run.restart = false;
            run.app.state = BootState::Stopping;
            run.cancel.close();
            run.health_request = None;
            run.app.health = Health::Unchecked;
            if let Some(session) = &run.session {
                session
                    .update(cx, |session, cx| session.shutdown(cx))
                    .detach();
            }
            cx.notify();
        }
    }

    pub fn restart(
        &mut self,
        target: &BootTarget,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Entity<Session>>>> {
        let changed = i18n::t("The Spring Boot launch changed. Check the service and try again.");
        if !self.is_current(target, cx) {
            return Task::ready(Err(anyhow::anyhow!(changed)));
        }
        let Some(run) = self.runs.get(&target.key).filter(|run| {
            run.target == *target
                && run.app.generation == generation
                && run.app.state == BootState::Running
        }) else {
            return Task::ready(Err(anyhow::anyhow!(changed)));
        };
        let reaped = run.reaped.clone();
        let debug = run.app.debug;
        let config = run.app.config.clone();
        let target = target.clone();
        self.stop(&target.key, cx);
        if let Some(run) = self.runs.get_mut(&target.key) {
            run.restart = true;
        }
        cx.spawn(async move |dashboard, cx| {
            // A service name can be reused. A completed stop only authorizes the
            // replacement of this same instance with its original launch values.
            if reaped.recv().await.is_ok() {
                anyhow::bail!("Unexpected service completion message");
            }
            dashboard.update(cx, |dashboard, cx| {
                ensure!(dashboard.is_current(&target, cx), "{changed}");
                let run = dashboard.runs.get_mut(&target.key).context(changed)?;
                ensure!(
                    run.app.generation == generation
                        && run.target == target
                        && std::mem::take(&mut run.restart)
                        && !run.app.state.active(),
                    "{changed}"
                );
                dashboard.start(&target.key, config, debug, cx)
            })?
        })
    }

    pub fn check_health(&mut self, key: &BootKey, port: u16, cx: &mut Context<Self>) -> Result<()> {
        self.authorize(key, cx)?;
        let run = self
            .runs
            .get_mut(key)
            .context("Start the application first")?;
        ensure!(
            run.app.state == BootState::Running
                && run.app.ports.contains(&port)
                && !run.cancel.is_closed()
                && run
                    .app
                    .config
                    .management_port
                    .is_none_or(|configured| configured == port)
                && run.health_request.is_none(),
            "Choose a verified management port on the running service"
        );
        let identity = run
            .observed
            .clone()
            .context("Application process changed")?;
        let path = run.app.config.health_path.clone();
        monitor::validate_health_path(&path)?;
        let generation = run.app.generation;
        let executor = cx.background_executor().clone();
        let task =
            cx.background_spawn(async move { identity.health(port, &path, &executor).await });
        run.app.health = Health::Checking;
        let key = key.clone();
        run.health_request = Some(cx.spawn(async move |this, cx| {
            let health = match task.await {
                Ok(status) => status,
                Err(error) => {
                    log::warn!("Spring Boot health check failed: {error}");
                    Health::Failed
                }
            };
            this.update(cx, |this, cx| {
                if let Some(run) = this
                    .runs
                    .get_mut(&key)
                    .filter(|run| run.app.generation == generation)
                {
                    run.health_request = None;
                    if run.app.state == BootState::Running
                        && run.app.ports.contains(&port)
                        && !run.cancel.is_closed()
                    {
                        run.app.health = health;
                    } else {
                        run.app.health = Health::Unchecked;
                    }
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
        Ok(())
    }
}

impl Instance {
    fn changes_display(&self, update: &process::Update) -> bool {
        if self.cancel.is_closed() {
            return false;
        }
        match update {
            process::Update::Line(_) => false,
            process::Update::Observed(_, pid, ports) => {
                self.app.state != BootState::Running
                    || self.app.pid != Some(*pid)
                    || &self.app.ports != ports
                    || self.app.message.is_some()
            }
            process::Update::Unknown => {
                self.app.state != BootState::Starting
                    || self.app.message.as_deref() != Some("Waiting for the application JVM")
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            process::Update::Launcher(_) => true,
        }
    }

    fn update(&mut self, update: process::Update) {
        match update {
            process::Update::Line(line) => {
                if self.logs.len() >= 1500 {
                    self.logs.pop_front();
                }
                self.logs.push_back(line);
            }
            process::Update::Observed(identity, pid, ports) if !self.cancel.is_closed() => {
                if self.app.pid != Some(pid) || self.app.ports != ports {
                    self.app.health = Health::Unchecked;
                    self.health_request = None;
                }
                self.observed = Some(identity);
                self.app.pid = Some(pid);
                self.app.ports = ports;
                self.app.state = BootState::Running;
                self.app.message = None;
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            process::Update::Launcher(pid) if !self.cancel.is_closed() => {
                self.app.message = Some("Listener checks require macOS or Linux".into());
                if self.app.config.mode == BootMode::Java {
                    self.app.pid = Some(pid);
                    self.app.state = BootState::Running;
                } else {
                    self.app.message = Some(
                        "Build launcher running. Application JVM not verified on this platform"
                            .into(),
                    );
                }
            }
            process::Update::Unknown if !self.cancel.is_closed() => {
                self.observed = None;
                self.app.pid = None;
                self.app.ports.clear();
                self.app.health = Health::Unchecked;
                self.health_request = None;
                self.app.message = Some("Waiting for the application JVM".into());
                self.app.state = BootState::Starting;
            }
            _ => {}
        }
    }

    fn finish(&mut self, result: Result<Option<i32>>) {
        self.health_request = None;
        self.session = None;
        self.observed = None;
        self.app.pid = None;
        self.app.ports.clear();
        self.app.health = Health::Unchecked;
        self.app.config = Default::default();
        self.app.message = None;
        self.app.state = match result {
            Err(error) => {
                self.app.message = Some(error.to_string());
                BootState::Failed
            }
            Ok(None) if self.debugger_failed => {
                self.app.message = Some("The Java debugger could not connect".into());
                BootState::Failed
            }
            Ok(None) => BootState::Stopped,
            Ok(Some(code)) => BootState::Exited(code),
        };
    }
}

impl Request {
    async fn execute(
        self,
        owner: &WeakEntity<SpringDashboard>,
        stop: async_channel::Receiver<()>,
        cx: &mut gpui::AsyncApp,
    ) -> Result<Option<i32>> {
        use futures::FutureExt as _;
        let generation = self.generation;
        let key = self.key.clone();
        let prepare = async {
            let marker = format!("-Dluma.boot.run={:032x}", rand::random::<u128>());
            let inputs = self.inputs;
            let stop_on_entry = inputs.config.stop_on_entry;
            let launch = cx
                .background_spawn({
                    let marker = marker.clone();
                    async move { inputs.resolve(&marker) }
                })
                .await?;
            let mut paths = Vec::new();
            let mut reply = None;
            let mut jdwp = None;
            if let Some(session) = self.debug {
                let (start, request) = futures::channel::oneshot::channel();
                let debug = crate::debugger::java::BootDebug {
                    launch: Some(start),
                    stop_on_entry,
                    stop: self.cancel,
                    reaped: self.reaped,
                };
                let (boot, arguments) = self
                    .java
                    .debug(
                        session,
                        launch.java.clone(),
                        launch.cwd.clone(),
                        self.builder.is_none(),
                        debug,
                        cx,
                    )
                    .await?;
                paths = arguments;
                let mut boot = boot.fuse();
                let (listener, respond) = futures::select_biased! {
                    request=request.fuse()=>request.context("The Java adapter did not start the application")?,
                    result=boot=>{result?;anyhow::bail!("Missing Java debug launcher");},
                    _=cx.background_executor().timer(Duration::from_secs(60)).fuse()=>anyhow::bail!("Java debugger launch timed out"),
                };
                let weak = owner.clone();
                let key = key.clone();
                cx.spawn(async move |cx| {
                    if boot.await.is_err()
                        && let Some(owner) = weak.upgrade()
                    {
                        owner.update(cx, |dashboard, cx| {
                            if let Some(run) = dashboard.runs.get_mut(&key).filter(|run| {
                                run.app.generation == generation && !run.cancel.is_closed()
                            }) {
                                run.debugger_failed = true;
                                run.cancel.close();
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
                reply = Some(respond);
                jdwp = Some(listener);
            } else if self.builder.is_none() {
                paths = self.java.java_args(cx).await?;
            }
            let builder = self.builder;
            let (command, launch) = cx
                .background_spawn(async move {
                    let command = match builder {
                        Some(builder) => builder.command(&launch, jdwp.as_deref()).await?,
                        None => launch.direct(paths, jdwp.as_deref())?,
                    };
                    anyhow::Ok((command, launch))
                })
                .await?;
            owner.update(cx, |this, cx| {
                let owner = this.authorize(&key, cx)?;
                ensure!(
                    owner
                        .read(cx)
                        .spring_project(key.tree)
                        .is_some_and(|slot| slot.revision == self.revision)
                        && this
                            .runs
                            .get(&key)
                            .is_some_and(|run| run.app.generation == generation
                                && !run.cancel.is_closed()
                                && this.is_current(&run.target, cx)),
                    "Spring Boot project changed before launch"
                );
                anyhow::Ok(())
            })??;
            anyhow::Ok((command, launch, marker, reply))
        };
        let (command, launch, marker, reply) = futures::select_biased! {
            _=stop.recv().fuse()=>return Ok(None),
            result=prepare.fuse()=>result?,
        };
        let (output, messages) = async_channel::bounded(256);
        let executor = cx.background_executor().clone();
        let worker = cx.background_spawn(process::run(
            command, launch, marker, reply, stop, output, executor,
        ));
        while let Ok(first) = messages.recv().await {
            if let Some(dashboard) = owner.upgrade() {
                dashboard.update(cx, |dashboard, cx| {
                    if let Some(run) = dashboard
                        .runs
                        .get_mut(&key)
                        .filter(|run| run.app.generation == generation)
                    {
                        // Log output must not rebuild the set of launch targets
                        // or refresh the main toolbar on every console write.
                        let mut state_changed = false;
                        let mut new_output = false;
                        let mut debug_output = Vec::new();
                        for update in std::iter::once(first)
                            .chain(std::iter::from_fn(|| messages.try_recv().ok()))
                            .take(128)
                        {
                            if let process::Update::Line(line) = &update {
                                new_output = true;
                                // The process reader has already redacted this line.
                                // Never mirror unfiltered bytes or another generation's log.
                                if run.session.is_some() {
                                    debug_output.push(format!("{line}\n"));
                                }
                            } else {
                                state_changed |= run.changes_display(&update);
                            }
                            run.update(update);
                        }
                        if state_changed
                            && let Some(pid) = run.app.pid
                            && let Some(session) = &run.session
                        {
                            session.update(cx, |session, cx| session.record_java_process(pid, cx));
                        }
                        if !debug_output.is_empty()
                            && let Some(session) = &run.session
                        {
                            session.update(cx, |session, cx| {
                                session.append_console_output(debug_output, cx)
                            });
                        }
                        if state_changed {
                            cx.notify();
                        } else if new_output {
                            cx.emit(BootLogUpdate(key.clone()));
                        }
                    }
                });
            }
        }
        worker.await
    }
}

#[cfg(all(test, target_os = "macos"))]
mod integration;
