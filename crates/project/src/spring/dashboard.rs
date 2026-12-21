mod build;
mod config;
mod monitor;
mod process;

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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BootKey {
    pub tree: WorktreeId,
    pub module: String,
    pub main: String,
    pub name: String,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    #[default]
    Java,
    Maven,
    Gradle,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootConfig {
    pub mode: BootMode,
    pub jdk: Option<PathBuf>,
    pub profiles: Vec<String>,
    pub env: BTreeMap<String, String>,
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
    logs: VecDeque<String>,
    cancel: async_channel::Sender<()>,
    reaped: async_channel::Receiver<()>,
    session: Option<Entity<Session>>,
    observed: Option<process::Identity>,
    health_request: Option<Task<()>>,
    debugger_failed: bool,
}

pub struct SpringDashboard {
    project: WeakEntity<Project>,
    roots: BTreeMap<WorktreeId, PathBuf>,
    saved: BTreeMap<WorktreeId, config::Settings>,
    warnings: Vec<String>,
    jdks: Vec<JdkInstallation>,
    generation: u64,
    runs: BTreeMap<BootKey, Instance>,
    loading: Option<Task<()>>,
    blank: VecDeque<String>,
    closed: bool,
}

impl Project {
    pub fn spring_dashboard(&mut self, cx: &mut Context<Self>) -> Entity<SpringDashboard> {
        let project = cx.entity();
        self.spring_dashboard
            .get_or_insert_with(|| cx.new(|cx| SpringDashboard::new(project, cx)))
            .clone()
    }
}

fn available(slot: &SpringProject) -> bool {
    matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete) && slot.serving()
}

impl SpringDashboard {
    fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        cx.observe(&project, |this, _, cx| this.sync(cx)).detach();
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
        cx.on_release(|this, _| this.cancel_all()).detach();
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
            saved: Default::default(),
            warnings: Vec::new(),
            jdks: Vec::new(),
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

    fn trusted_roots(&self, cx: &mut App) -> BTreeMap<WorktreeId, PathBuf> {
        let Some(owner) = self.project.upgrade() else {
            return BTreeMap::new();
        };
        let project = owner.read(cx);
        if self.closed || !project.is_local() || project.is_shared() {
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
        self.roots = self.trusted_roots(cx);
        let roots = self.roots.clone();
        self.runs.retain(|key, run| {
            if roots.contains_key(&key.tree) {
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
        self.saved.retain(|tree, _| roots.contains_key(tree));
        self.warnings.clear();
        self.loading = None;
        cx.notify();
        if roots.is_empty() {
            self.jdks.clear();
            return;
        }
        let Some(owner) = self.project.upgrade() else {
            return;
        };
        let excluded = owner.read(cx).local_java_roots(cx);
        let settings = java_runtime::jdk_settings(cx);
        let task = cx.background_spawn(async move {
            let inventory = java_runtime::scan_jdks(&settings, &excluded);
            let directory = storage();
            let entries = roots
                .into_iter()
                .map(|(tree, root)| (tree, config::load(&directory, tree, &root, &excluded)))
                .collect::<Vec<_>>();
            (inventory.installations, entries)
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
    pub fn jdks(&self) -> &[JdkInstallation] {
        &self.jdks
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

    pub fn apps(&self, cx: &App) -> Vec<BootApp> {
        let Some(owner) = self.project.upgrade() else {
            return Vec::new();
        };
        let project = owner.read(cx);
        if self.closed || project.is_shared() || !project.is_local() {
            return Vec::new();
        }
        let mut apps = BTreeMap::new();
        let inventory = project.task_store().read(cx).task_inventory().cloned();
        for tree in self.roots.keys().copied() {
            let Some(slot) = project.spring_project(tree).filter(|slot| available(slot)) else {
                continue;
            };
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
                if let Some(inventory) = &inventory {
                    for (_, scenario) in inventory.read(cx).worktree_scenarios_from_settings(tree) {
                        if let Some(config) =
                            config::from_scenario(&scenario, &key.module, &key.main)
                        {
                            let key = BootKey {
                                name: format!("IDE · {}", scenario.label),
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
        let original = key.clone();
        let target = BootKey {
            name,
            ..original.clone()
        };
        cx.spawn(async move |this, cx| {
            let (mut next, root, excluded) = this.update(cx, |this, cx| {
                let owner = this.authorize(&original, cx)?;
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
                    .clone();
                anyhow::Ok((next, root, owner.read(cx).local_java_roots(cx)))
            })??;
            let bytes = next.serialize()?;
            let old = next.fingerprint;
            let fingerprint = cx
                .background_spawn(async move {
                    config::publish(&storage(), &root, &excluded, old, &bytes)
                })
                .await?;
            next.fingerprint = Some(fingerprint);
            this.update(cx, |this, cx| {
                this.authorize(&target, cx)?;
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
        if !config.profiles.is_empty() {
            config.vm_args.push(format!(
                "-Dspring.profiles.active={}",
                config.profiles.join(",")
            ));
        }
        config.vm_args.push(marker.to_owned());
        if let Some(port) = config.port {
            if port != 0
                && let Err(error) =
                    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                && error.kind() == std::io::ErrorKind::AddrInUse
            {
                anyhow::bail!("Port {port} is already in use");
            }
            config.args.push(format!("--server.port={port}"));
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
            .arg(&self.main)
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
            let selection = java_runtime::resolve_jdk(
                &java_runtime::jdk_settings(cx),
                &root,
                Some(&module),
                JdkRole::Run,
                Some(&key.name),
            );
            let home = config
                .jdk
                .clone()
                .or(selection.home)
                .or_else(|| model.compiler.vm_location.clone())
                .or_else(|| slot.snapshot.default_sdk.clone())
                .context("Select a Spring Boot runtime JDK")?;
            let level =
                selection.language_level.max(
                    model.compiler.target.as_ref().and_then(|target| {
                        target.strip_prefix("1.").unwrap_or(target).parse().ok()
                    }),
                );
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
                        && this.runs.get(&key).is_some_and(
                            |run| run.app.generation == generation && !run.cancel.is_closed()
                        ),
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
                        run.update(first);
                        for _ in 0..127 {
                            let Ok(update) = messages.try_recv() else {
                                break;
                            };
                            run.update(update);
                        }
                        cx.notify();
                    }
                });
            }
        }
        worker.await
    }
}

#[cfg(all(test, target_os = "macos"))]
mod integration;
