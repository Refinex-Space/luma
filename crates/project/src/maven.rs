pub mod archive;
mod boot;
mod cache;
pub mod directory_edit;
pub mod environment;
pub mod graph;
mod model;
mod references;
mod runner;
pub mod test_run;
pub mod usage;

use crate::{
    Event, Project, Worktree, WorktreeId, build_snapshot,
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
pub(crate) use boot::BootRequest;
use futures::channel::oneshot;
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity};
pub use model::{
    MavenDependency, MavenModel, MavenModule, MavenPlugin, MavenProcessing, MavenProfile,
};
use runner::{Completion, Operation, Output, Request};
use settings::{MavenSettingsContent, SettingsFile, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use worktree::PathChange;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MavenStatus {
    Discovered,
    Syncing,
    Running(String),
    Ready,
    Succeeded,
    Tested(test_run::TestOutcome),
    Failed(String),
    Cancelled,
    Restricted,
}

pub struct MavenProject {
    pub directory: PathBuf,
    pub repository: Option<PathBuf>,
    environment_revision: u64,
    build_options: MavenSettingsContent,
    pub model: Option<Arc<MavenModel>>,
    pub snapshot: Option<Arc<build_snapshot::Restored>>,
    // Invalidating the displayed data must never re-enable a command.
    needs_sync: bool,
    pub usage: Option<Arc<usage::UsageReport>>,
    pub profiles: BTreeMap<String, bool>,
    pub offline: bool,
    pub status: MavenStatus,
    pub console: VecDeque<String>,
    pub version: Option<String>,
    pub launcher: Option<String>,
    pub java_version: Option<String>,
    pub importer_java_version: Option<String>,
    pub runner_java_version: Option<String>,
    pub stale: bool,
    auto_import_paused: bool,
    external_change: bool,
    pub build: Option<MavenBuild>,
    pub revision: u64,
    pub(crate) worktree: WorktreeId,
    pub is_workspace_project: bool,
}

pub struct MavenBuild {
    pub id: u64,
    pub goals: Option<String>,
    pub test_run: bool,
    pub module: Option<String>,
    pub started: Instant,
    pub duration: Option<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MavenAction<'a> {
    GenerateSources,
    Download {
        sources: bool,
        documentation: bool,
        dependency: Option<&'a str>,
    },
}

impl MavenAction<'_> {
    fn goals(self) -> anyhow::Result<Vec<String>> {
        let Self::Download {
            sources,
            documentation,
            dependency,
        } = self
        else {
            return Ok(vec!["generate-sources".into()]);
        };
        anyhow::ensure!(sources || documentation, "No Maven download selected");
        let mut goals = Vec::new();
        if sources {
            goals.push("org.apache.maven.plugins:maven-dependency-plugin:3.8.1:sources".into());
        }
        if documentation {
            goals.push("org.apache.maven.plugins:maven-dependency-plugin:3.8.1:resolve".into());
            goals.push("-Dclassifier=javadoc".into());
        }
        if let Some(coordinate) = dependency {
            let mut parts = coordinate.split(':');
            let group = parts.next().unwrap_or_default();
            let artifact = parts.next().unwrap_or_default();
            anyhow::ensure!(
                runner::identifier(group) && runner::identifier(artifact),
                "Invalid Maven dependency"
            );
            goals.push(format!("-DincludeGroupIds={group}"));
            goals.push(format!("-DincludeArtifactIds={artifact}"));
        }
        Ok(goals)
    }
}

impl MavenProject {
    pub fn requires_sync(&self) -> bool {
        self.needs_sync
    }

    pub(crate) fn current_model(&self) -> Option<&Arc<MavenModel>> {
        self.model.as_ref().filter(|_| {
            !self.needs_sync
                && !self.stale
                && matches!(
                    self.status,
                    MavenStatus::Ready
                        | MavenStatus::Succeeded
                        | MavenStatus::Running(_)
                        | MavenStatus::Tested(_)
                )
        })
    }

    // Starting a test and publishing its report both update the panel status.
    // Neither changes the imported processor paths or generated source roots.
    fn processing_inputs(&self) -> (WorktreeId, u64, bool, bool, bool) {
        (
            self.worktree,
            self.revision,
            self.stale,
            self.model.is_some(),
            matches!(self.status, MavenStatus::Restricted),
        )
    }

    fn new(directory: PathBuf, worktree: WorktreeId, config: &MavenSettingsContent) -> Self {
        Self {
            directory,
            repository: None,
            environment_revision: 0,
            build_options: Default::default(),
            worktree,
            is_workspace_project: false,
            profiles: initial_profiles(config),
            offline: config.offline.unwrap_or(false),
            model: None,
            snapshot: None,
            needs_sync: false,
            usage: None,
            status: MavenStatus::Discovered,
            console: VecDeque::new(),
            version: None,
            launcher: None,
            java_version: None,
            importer_java_version: None,
            runner_java_version: None,
            stale: false,
            auto_import_paused: false,
            external_change: false,
            build: None,
            revision: 0,
        }
    }
    fn restrict(&mut self) {
        self.repository = None;
        self.status = MavenStatus::Restricted;
        self.model = None;
        self.snapshot = None;
        self.usage = None;
        self.console.clear();
        self.build = None;
        self.version = None;
        self.java_version = None;
        self.importer_java_version = None;
        self.runner_java_version = None;
        self.launcher = None;
        self.stale = true;
    }
    fn line(&mut self, text: String) {
        if self.console.len() >= 2000 {
            self.console.pop_front();
        }
        self.console.push_back(text);
    }
}

fn excluded_directory(name: &str) -> bool {
    matches!(name, "target" | ".git" | ".m2" | "node_modules" | ".gradle")
}

fn is_build_file(name: &str) -> bool {
    matches!(
        name,
        "pom.xml"
            | "mvnw"
            | "mvnw.cmd"
            | "maven.config"
            | "jvm.config"
            | "maven-wrapper.properties"
            | "maven-wrapper.jar"
            | "extensions.xml"
    )
}

fn excluded(config: &MavenSettingsContent, directory: &Path) -> bool {
    config
        .ignored_projects
        .iter()
        .chain(&config.unlinked_projects)
        .flatten()
        .any(|path| directory.starts_with(path))
}

fn initial_profiles(settings: &MavenSettingsContent) -> BTreeMap<String, bool> {
    settings
        .profiles
        .iter()
        .flatten()
        .map(|item| {
            if let Some(name) = item.strip_prefix('!') {
                (name.to_owned(), false)
            } else {
                (item.clone(), true)
            }
        })
        .collect()
}

struct Job {
    worktree: WorktreeId,
    directory: PathBuf,
    generation: u64,
    cancel: async_channel::Sender<()>,
    cancel_requested: bool,
    import: bool,
    description: bool,
    analyze: bool,
    refresh_after_success: bool,
    test_module: Option<PathBuf>,
    reload: Option<Reload>,
}

#[derive(Clone, Copy)]
enum ReloadError {
    Busy,
    Changed,
    Restricted,
    Unavailable,
    Cancelled,
    Failed,
}

impl ReloadError {
    fn error(self) -> anyhow::Error {
        anyhow::Error::msg(match self {
            Self::Busy => i18n::t("Maven is already running"),
            Self::Changed => i18n::t("Maven project changed. Select the project again."),
            Self::Restricted => i18n::t("Trust this project to import or run Maven goals"),
            Self::Unavailable => i18n::t("Maven is unavailable in this workspace"),
            Self::Cancelled => i18n::t("Maven import cancelled"),
            Self::Failed => i18n::t("Maven import failed. Check the Maven settings and try again."),
        })
    }
}

#[derive(PartialEq, Eq)]
struct ReloadTarget {
    tree: WorktreeId,
    root: Arc<Path>,
    directory: PathBuf,
    pom: worktree::Entry,
    trust: WorktreeTrustVersion,
}

impl ReloadTarget {
    fn capture(
        project: &Project,
        tree: WorktreeId,
        directory: &Path,
        cx: &App,
    ) -> Result<Self, ReloadError> {
        if !project.is_local() || project.is_shared() {
            return Err(ReloadError::Unavailable);
        }
        let handle = project
            .worktree_for_id(tree, cx)
            .ok_or(ReloadError::Changed)?;
        let worktree = handle.read(cx);
        let root = worktree.abs_path();
        if !worktree.is_local()
            || !worktree.is_visible()
            || worktree.is_single_file()
            || !directory.is_absolute()
            || !directory.starts_with(&root)
            || excluded(&user_config(cx), directory)
        {
            return Err(ReloadError::Changed);
        }
        let trust = TrustedWorktrees::try_get_global(cx)
            .and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
            })
            .ok_or(ReloadError::Restricted)?;
        let path = project
            .find_project_path(directory.join("pom.xml"), cx)
            .filter(|path| path.worktree_id == tree)
            .ok_or(ReloadError::Changed)?;
        let pom = worktree
            .entry_for_path(&path.path)
            .ok_or(ReloadError::Changed)?;
        let settings =
            <worktree::WorktreeSettings as settings::Settings>::get(Some((&path).into()), cx);
        if !pom.is_file()
            || pom.is_fifo
            || path.path.components().any(excluded_directory)
            || settings.is_path_private(&path.path)
            || settings.is_path_hidden(&path.path)
            || settings.is_path_excluded(&path.path)
            || !path.path.ancestors().all(|ancestor| {
                worktree.entry_for_path(ancestor).is_some_and(|entry| {
                    !entry.is_hidden
                        && !entry.is_private
                        && !entry.is_external
                        && !entry.is_ignored
                        && entry.canonical_path.is_none()
                })
            })
            || project.get_open_buffer(&path, cx).is_some_and(|buffer| {
                let buffer = buffer.read(cx);
                buffer.is_dirty() || buffer.has_conflict()
            })
        {
            return Err(ReloadError::Changed);
        }
        Ok(Self {
            tree,
            root,
            directory: directory.to_owned(),
            pom: pom.clone(),
            trust,
        })
    }

    fn current(&self, store: &MavenStore, cx: &App) -> bool {
        store.enabled
            && !store.closed
            && !store.excluded(&self.directory)
            && !store.members.contains(&self.directory)
            && store.get(&self.directory).is_some_and(|reactor| {
                reactor.worktree == self.tree && reactor.status != MavenStatus::Restricted
            })
            && store.project.upgrade().is_some_and(|project| {
                Self::capture(project.read(cx), self.tree, &self.directory, cx)
                    .is_ok_and(|current| current == *self)
            })
    }
}

/// Inputs bound to the confirmation shown by Project Structure. Do not reuse
/// it if the reactor was discovered, replaced, or reconfigured in the meantime.
#[derive(PartialEq, Eq)]
pub struct MavenReload {
    target: ReloadTarget,
    config: MavenSettingsContent,
    profiles: BTreeMap<String, bool>,
    revision: Option<(u64, u64)>,
    java: [crate::java_runtime::JdkSelection; 3],
    launcher_files: Vec<worktree::Entry>,
}

struct Reload {
    target: ReloadTarget,
    result: oneshot::Sender<Result<(), ReloadError>>,
    cancelled: bool,
}

impl Reload {
    fn finish(self, result: Result<(), ReloadError>) {
        if self.result.send(result).is_err() {
            log::debug!("Maven reload owner closed");
        }
    }
}

pub struct MavenStore {
    project: WeakEntity<Project>,
    config: MavenSettingsContent,
    java: settings::JdkSettingsContent,
    roots: BTreeMap<PathBuf, MavenProject>,
    discovery: Option<Task<()>>,
    pending_reload: Option<Reload>,
    pause_initial_imports: bool,
    job: Option<Job>,
    testing: Option<test_run::TestSession>,
    queue: BTreeMap<PathBuf, ImportReason>,
    generation: u64,
    enabled: bool,
    closed: bool,
    // After a collaboration session, even a previously trusted reactor may
    // contain a newly edited wrapper. Require an explicit sync for each root.
    resumed_roots: Option<BTreeSet<PathBuf>>,
    members: BTreeSet<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportReason {
    Automatic,
    Requested(WorktreeId),
}

impl Project {
    pub fn maven_store(&self) -> Option<&Entity<MavenStore>> {
        self.maven.as_ref()
    }

    pub fn prepare_maven_reload(
        &self,
        tree: WorktreeId,
        directory: &Path,
        cx: &App,
    ) -> anyhow::Result<MavenReload> {
        use crate::java_runtime::{JdkRole, jdk_settings, resolve_jdk};
        let target =
            ReloadTarget::capture(self, tree, directory, cx).map_err(ReloadError::error)?;
        let mut config = user_config(cx);
        let local = project_options(tree, directory, &target.root, cx);
        apply_build_options(&mut config, &local);
        let mut profiles = initial_profiles(&config);
        let mut revision = None;
        if let Some(store) = self.maven_store() {
            let model = store.read(cx);
            if !model.enabled() || model.closed || model.members.contains(directory) {
                return Err(ReloadError::Unavailable.error());
            }
            if let Some(reactor) = model.get(directory) {
                if reactor.status == MavenStatus::Restricted || reactor.worktree != tree {
                    return Err(ReloadError::Restricted.error());
                }
                config.offline = Some(reactor.offline);
                profiles.clone_from(&reactor.profiles);
                revision = Some((reactor.revision, reactor.environment_revision));
            }
        }
        let mut launcher_files = Vec::new();
        for parent in directory
            .ancestors()
            .take_while(|path| path.starts_with(&target.root))
        {
            for file in [
                "mvnw",
                "mvnw.cmd",
                ".mvn/wrapper/maven-wrapper.properties",
                ".mvn/wrapper/maven-wrapper.jar",
                ".mvn/maven.config",
                ".mvn/jvm.config",
                ".mvn/extensions.xml",
            ] {
                let Some(path) = self.find_project_path(parent.join(file), cx) else {
                    continue;
                };
                if let Some(entry) = self.entry_for_path(&path, cx) {
                    if path.worktree_id != tree
                        || self.get_open_buffer(&path, cx).is_some_and(|buffer| {
                            let buffer = buffer.read(cx);
                            buffer.is_dirty() || buffer.has_conflict()
                        })
                    {
                        return Err(ReloadError::Changed.error());
                    }
                    launcher_files.push(entry.clone());
                }
            }
        }
        let settings = jdk_settings(cx);
        let java = [
            JdkRole::MavenImporter,
            JdkRole::MavenToolchain,
            JdkRole::Compiler,
        ]
        .map(|role| resolve_jdk(&settings, &target.root, None, role, None));
        Ok(MavenReload {
            target,
            config,
            profiles,
            revision,
            java,
            launcher_files,
        })
    }

    /// Runs Maven only after the user confirms the selected reactor in Project Structure.
    pub fn reload_maven_root(
        &mut self,
        request: MavenReload,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        match self.prepare_maven_reload(request.target.tree, &request.target.directory, cx) {
            Ok(current) if request == current => {}
            Ok(_) => return Task::ready(Err(ReloadError::Changed.error())),
            Err(error) => return Task::ready(Err(error)),
        }
        let target = request.target;
        if let Some(store) = self.maven_store() {
            let store = store.read(cx);
            if store.closed {
                return Task::ready(Err(ReloadError::Unavailable.error()));
            }
            if store.job.is_some() || store.pending_reload.is_some() || !store.queue.is_empty() {
                return Task::ready(Err(ReloadError::Busy.error()));
            }
        }
        let fresh = self.maven.is_none();
        let store = self.maven(cx);
        let (result, completed) = oneshot::channel();
        store.update(cx, |store, _| {
            store.pause_initial_imports |= fresh;
            store.pending_reload = Some(Reload {
                target,
                result,
                cancelled: false,
            });
        });
        // authorized_tree needs to read Project, which is still borrowed here.
        let store = store.downgrade();
        cx.defer(move |cx| {
            if let Some(store) = store.upgrade() {
                store.update(cx, |store, cx| {
                    if store.pending_reload.is_some()
                        && store.discovery.as_ref().is_none_or(Task::is_ready)
                    {
                        store.start_pending_reload(cx);
                    }
                });
            }
        });
        cx.spawn(async move |_, _| {
            completed
                .await
                .unwrap_or(Err(ReloadError::Changed))
                .map_err(ReloadError::error)
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn apply_processing_fixture(
        &mut self,
        tree: WorktreeId,
        effective: &str,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let modules = model::parse_effective(effective)
            .map_err(|_| anyhow::anyhow!("Invalid Maven fixture"))?;
        let [module] = modules.as_slice() else {
            anyhow::bail!("Expected one Maven module")
        };
        let directory = module
            .directory()
            .ok_or_else(|| anyhow::anyhow!("Missing Maven directory"))?
            .to_owned();
        anyhow::ensure!(
            self.java_project(tree)
                .and_then(|s| s.snapshot())
                .and_then(|s| s.module(&directory))
                .is_some(),
            "Missing Java fixture import"
        );
        self.maven(cx).update(cx, |store, cx| {
            let mut reactor = MavenProject::new(directory.clone(), tree, &store.config);
            reactor.status = MavenStatus::Ready;
            reactor.revision = store.get(&directory).map_or(1, |old| old.revision + 1);
            reactor.model = Some(Arc::new(MavenModel {
                modules,
                profiles: Vec::new(),
                graph: None,
            }));
            store.roots.insert(directory, reactor);
            cx.notify();
        });
        Ok(())
    }

    pub fn maven(&mut self, cx: &mut Context<Self>) -> Entity<MavenStore> {
        let project = cx.entity();
        self.maven
            .get_or_insert_with(|| {
                let store = cx.new(|cx| MavenStore::new(project, cx));
                let mut previous = BTreeMap::new();
                cx.observe(&store, move |project, store, cx| {
                    let current = store
                        .read(cx)
                        .roots()
                        .map(|root| (root.directory.clone(), root.processing_inputs()))
                        .collect::<BTreeMap<_, _>>();
                    if current == previous {
                        return;
                    }
                    let changed = previous
                        .iter()
                        .chain(&current)
                        .filter(|(key, _)| previous.get(*key) != current.get(*key))
                        .map(|(_, state)| state.0)
                        .collect::<BTreeSet<_>>();
                    previous = current;
                    for tree in changed {
                        project.java_processing_changed(tree, cx);
                    }
                })
                .detach();
                store
            })
            .clone()
    }
}

fn user_config(cx: &App) -> MavenSettingsContent {
    cx.global::<SettingsStore>()
        .get_content_for_file(SettingsFile::User)
        .and_then(|settings| settings.project.maven.clone())
        .unwrap_or_default()
}

fn maven_jdk_changed(
    previous: &settings::JdkSettingsContent,
    current: &settings::JdkSettingsContent,
    root: &Path,
) -> bool {
    let binding = |config: &settings::JdkSettingsContent| {
        config
            .projects
            .as_ref()
            .and_then(|projects| projects.get(root.to_str()?))
            .map(|project| {
                (
                    project.maven_importer.clone(),
                    project.maven_runner.clone(),
                    project.maven_toolchain.clone(),
                    project.compiler.clone(),
                    project.language_level,
                )
            })
            .unwrap_or_default()
    };
    binding(previous) != binding(current)
}

fn test_jdk_changed(
    previous: &settings::JdkSettingsContent,
    current: &settings::JdkSettingsContent,
    root: &Path,
    module: &Path,
) -> bool {
    use crate::java_runtime::{JdkRole, resolve_jdk};

    let binding = |settings: &settings::JdkSettingsContent| {
        let project = settings
            .projects
            .as_ref()
            .and_then(|projects| projects.get(root.to_str()?));
        (
            resolve_jdk(settings, root, Some(module), JdkRole::Run, None),
            resolve_jdk(settings, root, Some(module), JdkRole::Compiler, None),
            // The fork retains its executable but not its task label.
            project.and_then(|project| project.runs.clone()),
            project.and_then(|project| project.jdtls.clone()),
        )
    };
    binding(previous) != binding(current)
}

fn project_options(
    tree: WorktreeId,
    directory: &Path,
    root: &Path,
    cx: &App,
) -> MavenSettingsContent {
    let store = cx.global::<SettingsStore>();
    let mut options = MavenSettingsContent::default();
    for (relative, settings) in store.local_settings(tree) {
        if directory.starts_with(root.join(relative.as_std_path()))
            && let Some(local) = &settings.maven
        {
            apply_build_options(&mut options, local);
        }
    }
    options
}

fn apply_build_options(config: &mut MavenSettingsContent, local: &MavenSettingsContent) {
    macro_rules! allow {
        ($($field:ident),*) => {
            $(if local.$field.is_some() { config.$field.clone_from(&local.$field); })*
        };
    }
    allow!(
        recursive,
        print_errors,
        update_snapshots,
        skip_tests,
        output_level,
        checksum_policy,
        failure_mode,
        threads,
        test_reruns,
        trim_test_stack_trace
    );
}

impl MavenProject {
    pub fn project_skip_tests(&self) -> Option<bool> {
        self.build_options.skip_tests
    }

    fn execution_config(&self, user: &MavenSettingsContent) -> MavenSettingsContent {
        let mut config = user.clone();
        apply_build_options(&mut config, &self.build_options);
        config
    }
}

impl MavenStore {
    #[cfg(test)]
    pub(crate) fn fail_processing_fixture(&mut self, directory: &Path, cx: &mut Context<Self>) {
        let reactor = self.roots.get_mut(directory).expect("Imported reactor");
        reactor.stale = true;
        reactor.status = MavenStatus::Failed("test profile".into());
        cx.notify();
    }

    pub(crate) fn processing_models(&self, tree: WorktreeId) -> Vec<Arc<MavenModel>> {
        self.roots()
            .filter(|root| {
                self.enabled
                    && root.worktree == tree
                    && !matches!(root.status, MavenStatus::Restricted)
            })
            .filter_map(|root| root.model.clone())
            .collect()
    }

    fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&project, Self::on_project).detach();
        cx.observe_global::<SettingsStore>(|this, cx| {
            let config = user_config(cx);
            let java = crate::java_runtime::jdk_settings(cx);
            let policy_changed = this.config != config;
            for reactor in this.roots.values_mut() {
                if reactor
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| !snapshot.visibility_current(cx) || policy_changed)
                {
                    reactor.snapshot = None;
                    cx.notify();
                }
            }
            let mut previous = this.config.clone();
            previous.auto_import = config.auto_import;
            previous.auto_reload_external = config.auto_reload_external;
            previous.skip_tests = config.skip_tests;
            previous.installations.clone_from(&config.installations);
            previous
                .ignored_projects
                .clone_from(&config.ignored_projects);
            previous
                .unlinked_projects
                .clone_from(&config.unlinked_projects);
            let maven_changed = previous != config;
            if this.java != java
                && let Some(job) = &this.job
                && let Some(module) = &job.test_module
                && this
                    .project
                    .upgrade()
                    .and_then(|project| project.read(cx).worktree_for_id(job.worktree, cx))
                    .is_none_or(|tree| {
                        test_jdk_changed(&this.java, &java, &tree.read(cx).abs_path(), module)
                    })
            {
                this.abort();
                cx.notify();
            }
            if this.pending_reload.as_ref().is_some_and(|reload| {
                maven_changed
                    || excluded(&config, &reload.target.directory)
                    || maven_jdk_changed(&this.java, &java, &reload.target.root)
            }) {
                this.reject_pending(ReloadError::Changed);
            }
            let changed = this
                .roots
                .iter()
                .filter_map(|(path, reactor)| {
                    let worktree = this
                        .project
                        .upgrade()?
                        .read(cx)
                        .worktree_for_id(reactor.worktree, cx)?;
                    let root = worktree.read(cx).abs_path();
                    (maven_changed
                        || maven_jdk_changed(&this.java, &java, &root)
                        || project_options(reactor.worktree, path, &root, cx)
                            != reactor.build_options)
                        .then(|| path.clone())
                })
                .collect::<BTreeSet<_>>();
            this.java = java;
            this.config = config;
            if changed.is_empty() && !policy_changed {
                return;
            }
            if this
                .running()
                .is_some_and(|root| changed.contains(root) || this.excluded(root))
            {
                this.abort();
            }
            if policy_changed {
                this.queue
                    .retain(|path, _| !maven_changed && !excluded(&this.config, path));
                this.roots.retain(|path, _| !excluded(&this.config, path));
                this.rebuild_members();
                cx.notify();
            }
            for reactor in this
                .roots
                .values_mut()
                .filter(|item| changed.contains(&item.directory))
            {
                if let Some(tree) = this
                    .project
                    .upgrade()
                    .and_then(|project| project.read(cx).worktree_for_id(reactor.worktree, cx))
                {
                    reactor.build_options = project_options(
                        reactor.worktree,
                        &reactor.directory,
                        &tree.read(cx).abs_path(),
                        cx,
                    );
                }
                if previous.offline != this.config.offline {
                    reactor.offline = this.config.offline.unwrap_or(false);
                }
                if previous.profiles != this.config.profiles {
                    reactor.profiles = initial_profiles(&this.config);
                }
                reactor.snapshot = None;
                reactor.importer_java_version = None;
                reactor.runner_java_version = None;
                reactor.java_version = None;
                reactor.usage = None;
                reactor.stale = true;
            }
            this.discover(cx);
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                let (store, paths, revoke) = match event {
                    TrustedWorktreesEvent::Restricted(store, paths) => (store, paths, true),
                    TrustedWorktreesEvent::Trusted(store, paths) => (store, paths, false),
                };
                let Some(project) = this.project.upgrade() else {
                    return;
                };
                if *store != project.read(cx).worktree_store().downgrade() {
                    return;
                }
                if revoke {
                    if this.pending_reload.as_ref().is_some_and(|reload| {
                        paths.is_empty() || paths.contains(&PathTrust::Worktree(reload.target.tree))
                    }) {
                        this.reject_pending(ReloadError::Changed);
                    }
                    let affected = |reactor: &MavenProject| {
                        paths.is_empty() || paths.contains(&PathTrust::Worktree(reactor.worktree))
                    };
                    if this
                        .job
                        .as_ref()
                        .and_then(|job| this.roots.get(&job.directory))
                        .is_some_and(affected)
                    {
                        this.abort();
                    }
                    for reactor in this.roots.values_mut().filter(|item| affected(item)) {
                        this.queue.remove(&reactor.directory);
                        reactor.restrict();
                    }
                    cx.notify();
                } else {
                    for reactor in this.roots.values_mut() {
                        if paths.contains(&PathTrust::Worktree(reactor.worktree))
                            && reactor.status == MavenStatus::Restricted
                        {
                            reactor.status = MavenStatus::Discovered;
                            reactor.stale = false;
                        }
                    }
                    this.discover(cx);
                }
            })
            .detach();
        }
        let service = cx.weak_entity();
        cx.defer(move |cx| {
            if let Some(service) = service.upgrade() {
                service.update(cx, |this, cx| this.discover(cx));
            }
        });
        Self {
            project: project.downgrade(),
            config: user_config(cx),
            java: crate::java_runtime::jdk_settings(cx),
            roots: BTreeMap::new(),
            discovery: None,
            pending_reload: None,
            pause_initial_imports: false,
            generation: 0,
            job: None,
            testing: None,
            queue: BTreeMap::new(),
            enabled: false,
            closed: false,
            resumed_roots: None,
            members: BTreeSet::new(),
        }
    }

    pub fn roots(&self) -> impl Iterator<Item = &MavenProject> {
        self.roots.values().filter(|reactor| {
            !self.members.contains(&reactor.directory) && !self.unlinked(&reactor.directory)
        })
    }

    pub fn unlinked(&self, directory: &Path) -> bool {
        self.config
            .unlinked_projects
            .iter()
            .flatten()
            .any(|path| directory.starts_with(path))
    }

    pub fn excluded(&self, directory: &Path) -> bool {
        excluded(&self.config, directory)
    }

    pub fn target_for_pom(&self, pom: &Path) -> Option<(&MavenProject, Option<String>)> {
        let directory = pom.parent()?;
        if !pom.ends_with("pom.xml") || !self.roots.contains_key(directory) {
            return None;
        }
        if !self.members.contains(directory) {
            return Some((self.get(directory)?, None));
        }
        self.roots().find_map(|root| {
            if !directory.starts_with(&root.directory) {
                return None;
            }
            let mut modules = root
                .model
                .as_ref()?
                .modules
                .iter()
                .filter(|module| module.directory() == Some(directory));
            let module = modules.next()?;
            modules.next().is_none().then(|| {
                (
                    root,
                    Some(format!("{}:{}", module.group_id, module.artifact_id)),
                )
            })
        })
    }

    pub fn user_xml(&self, toolchains: bool) -> anyhow::Result<PathBuf> {
        let (configured, name) = if toolchains {
            (&self.config.toolchains, "toolchains.xml")
        } else {
            (&self.config.settings, "settings.xml")
        };
        match configured {
            Some(value) => runner::configured_path(value),
            None => Ok(paths::home_dir().join(".m2").join(name)),
        }
    }

    fn should_import(&self, directory: &Path) -> bool {
        let Some(reactor) = self.get(directory) else {
            return false;
        };
        let external = self
            .config
            .auto_reload_external
            .unwrap_or(self.config.auto_import.is_none());
        let auto = self.config.auto_import == Some(true)
            || (external && reactor.external_change && reactor.model.is_some());
        auto && (reactor.status == MavenStatus::Discovered || reactor.stale)
            && reactor.status != MavenStatus::Restricted
            && !reactor.auto_import_paused
            && !self.excluded(directory)
            && !self.members.contains(directory)
            && !self.job.as_ref().is_some_and(|job| {
                job.import && !job.cancel_requested && job.directory == directory
            })
            && self
                .resumed_roots
                .as_ref()
                .is_none_or(|resumed| resumed.contains(directory))
            && !self.waiting_for_parent(directory)
    }

    fn waiting_for_parent(&self, directory: &Path) -> bool {
        directory.ancestors().skip(1).any(|dir| {
            !self.members.contains(dir)
                && self.get(dir).is_some_and(|parent| parent.model.is_none())
        })
    }
    pub fn get(&self, directory: &Path) -> Option<&MavenProject> {
        self.roots.get(directory)
    }
    pub fn settings(&self) -> &MavenSettingsContent {
        &self.config
    }
    pub fn java_settings(
        &self,
        reactor: &MavenProject,
        cx: &App,
    ) -> Option<&settings::JdkProjectSettings> {
        let project = self.project.upgrade()?;
        let worktree = project.read(cx).worktree_for_id(reactor.worktree, cx)?;
        self.java
            .projects
            .as_ref()?
            .get(worktree.read(cx).abs_path().to_str()?)
    }
    /// Return only a live, unambiguous JDT import. Maven's own VM is not a project SDK.
    pub fn java_snapshot(
        &self,
        reactor: &MavenProject,
        cx: &App,
    ) -> Option<Arc<crate::java_project::JavaProjectSnapshot>> {
        let project = self.project.upgrade()?;
        let state = project.read(cx).java_project(reactor.worktree)?;
        if state.status() != &crate::java_project::JavaImportStatus::Ready {
            return None;
        }
        state.snapshot().cloned()
    }
    pub fn running(&self) -> Option<&Path> {
        self.job.as_ref().map(|job| job.directory.as_path())
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn on_project(&mut self, project: Entity<Project>, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::LanguageServerRemoved(id)
                if self.testing.as_ref().is_some_and(|test| test.server == *id) =>
            {
                self.abort();
                cx.notify();
            }
            Event::WorktreeAdded(_)
            | Event::WorktreeRemoved(_)
            | Event::RemoteIdChanged(_)
            | Event::Closed => {
                if matches!(event, Event::RemoteIdChanged(_)) {
                    self.resumed_roots = Some(BTreeSet::new());
                }
                self.closed |= matches!(event, Event::Closed);
                if matches!(event, Event::Closed)
                    || !project.read(cx).is_local()
                    || project.read(cx).is_shared()
                {
                    self.reject_pending(ReloadError::Changed);
                    self.queue.clear();
                    self.abort();
                    self.discovery = None;
                    self.enabled = false;
                    self.roots.clear();
                    self.members.clear();
                    cx.notify();
                    return;
                }
                for reactor in self.roots.values_mut() {
                    if reactor.snapshot.take().is_some() {
                        cx.notify();
                    }
                }
                if let Event::WorktreeRemoved(id) = event {
                    if self
                        .pending_reload
                        .as_ref()
                        .is_some_and(|reload| reload.target.tree == *id)
                    {
                        self.reject_pending(ReloadError::Changed);
                    }
                    if self
                        .job
                        .as_ref()
                        .and_then(|job| self.roots.get(&job.directory))
                        .is_some_and(|root| root.worktree == *id)
                    {
                        self.abort()
                    }
                    self.roots.retain(|_, root| root.worktree != *id);
                    self.queue.retain(|path, _| self.roots.contains_key(path));
                }
                self.discover(cx);
            }
            Event::BufferEdited { buffer_id, .. } => {
                if let Some(buffer) = project.read(cx).buffer_for_id(*buffer_id, cx)
                    && let Some(file) = buffer.read(cx).file().and_then(|file| file.as_local())
                    && let path = file.abs_path(cx)
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(is_build_file)
                {
                    for reactor in self.roots.values_mut() {
                        if path.starts_with(&reactor.directory) && reactor.snapshot.take().is_some()
                        {
                            cx.notify();
                        }
                    }
                }
            }
            Event::WorktreeUpdatedEntries(tree, changes) => {
                let Some(worktree) = project.read(cx).worktree_for_id(*tree, cx) else {
                    return;
                };
                let tree_root = worktree.read(cx).abs_path();
                let mut refresh = false;
                // Never launch a build on edit. Invalidate only explicit bytecode results.
                let mut invalidated = false;
                let mut cancel_analysis = false;
                for reactor in self
                    .roots
                    .values_mut()
                    .filter(|reactor| reactor.worktree == *tree)
                {
                    let analyzing = self
                        .job
                        .as_ref()
                        .is_some_and(|job| job.analyze && job.directory == reactor.directory);
                    if (reactor.usage.is_some() || analyzing)
                        && changes.iter().any(|(path, _, change)| {
                            *change != PathChange::Loaded
                                && !path.components().any(excluded_directory)
                                && tree_root
                                    .join(path.as_std_path())
                                    .starts_with(&reactor.directory)
                        })
                    {
                        reactor.usage = None;
                        invalidated = true;
                        cancel_analysis |= analyzing;
                    }
                }
                if cancel_analysis {
                    self.abort();
                }
                if invalidated {
                    cx.notify();
                }
                let mut cancel_import = false;
                for (path, _, change) in changes.iter() {
                    if !path.file_name().is_some_and(is_build_file) {
                        continue;
                    }
                    if path.components().any(excluded_directory) {
                        continue;
                    }
                    refresh = true;
                    if *change != PathChange::Loaded {
                        let changed = tree_root.join(path.as_std_path());
                        if self.excluded(&changed) {
                            continue;
                        }
                        if self.pending_reload.as_ref().is_some_and(|reload| {
                            reload.target.tree == *tree
                                && changed.starts_with(&reload.target.directory)
                        }) {
                            self.reject_pending(ReloadError::Changed);
                        }
                        // Worktree::write_file refreshes the entry before BufferEvent::Saved.
                        let saving = project.read(cx).buffer_store().read(cx).is_saving(
                            &crate::ProjectPath {
                                worktree_id: *tree,
                                path: path.clone(),
                            },
                        );
                        for reactor in self.roots.values_mut().filter(|root| {
                            root.worktree == *tree && changed.starts_with(&root.directory)
                        }) {
                            cancel_import |= self.job.as_ref().is_some_and(|job| {
                                job.directory == reactor.directory
                                    && (job.import || job.description || self.testing.is_some())
                            });
                            reactor.auto_import_paused = false;
                            if path.file_name() != Some("pom.xml") {
                                reactor.environment_revision += 1;
                            }
                            reactor.snapshot = None;
                            reactor.external_change = !saving;
                            reactor.stale = true;
                        }
                    }
                }
                if refresh {
                    cx.notify();
                    if cancel_import {
                        self.abort();
                    }
                    self.discover(cx);
                }
            }
            _ => {}
        }
    }

    fn discover(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            self.reject_pending(ReloadError::Changed);
            return;
        };
        let project = project.read(cx);
        self.enabled = !self.closed && project.is_local() && !project.is_shared();
        if project.is_shared() {
            self.resumed_roots = Some(BTreeSet::new());
        }
        if !self.enabled {
            self.reject_pending(ReloadError::Unavailable);
            return;
        }
        let trees = project
            .worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                (tree.is_local() && tree.is_visible() && !tree.is_single_file())
                    .then(|| tree.snapshot())
            })
            .collect::<Vec<_>>();
        self.discovery = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let candidates = cx
                .background_spawn(async move { cache::discover(trees) })
                .await;
            let Some(this) = this.upgrade() else { return };
            let (lookups, mut available) = this.update(cx, |this, cx| {
                this.install_candidates(candidates, cx);
                (this.lookups(cx), this.available_memory())
            });
            let this = this.downgrade();
            for lookup in lookups {
                let (owner, snapshots, left) = cx
                    .background_spawn(async move { lookup.read(available) })
                    .await;
                available = left;
                let Some(this) = this.upgrade() else { return };
                this.update(cx, |store, cx| store.restore(owner, snapshots, cx));
            }
        }));
    }

    fn install_candidates(
        &mut self,
        candidates: BTreeMap<PathBuf, WorktreeId>,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            self.reject_pending(ReloadError::Unavailable);
            return;
        }
        if self
            .job
            .as_ref()
            .is_some_and(|job| candidates.get(&job.directory) != Some(&job.worktree))
        {
            self.abort()
        }
        self.roots
            .retain(|directory, reactor| candidates.get(directory) == Some(&reactor.worktree));
        let restricted = self.project.upgrade().and_then(|project| {
            TrustedWorktrees::try_get_global(cx).map(|trusted| {
                trusted
                    .read(cx)
                    .restricted_worktrees(&project.read(cx).worktree_store(), cx)
            })
        });
        // A store created for one confirmed import must not enroll its neighbors
        // in automatic execution. Later edits or explicit syncs can resume them.
        let pause_initial_imports = std::mem::take(&mut self.pause_initial_imports);
        for (directory, tree) in candidates {
            if self.excluded(&directory)
                && !self
                    .config
                    .ignored_projects
                    .iter()
                    .flatten()
                    .any(|path| path == &directory)
            {
                continue;
            }
            self.roots.entry(directory.clone()).or_insert_with(|| {
                let mut reactor = MavenProject::new(directory, tree, &self.config);
                reactor.auto_import_paused = pause_initial_imports;
                if let Some(worktree) = self
                    .project
                    .upgrade()
                    .and_then(|project| project.read(cx).worktree_for_id(tree, cx))
                {
                    let root = worktree.read(cx).abs_path();
                    reactor.is_workspace_project = reactor
                        .directory
                        .strip_prefix(&root)
                        .is_ok_and(crate::java_project::is_project_directory);
                    reactor.build_options = project_options(tree, &reactor.directory, &root, cx);
                }
                if restricted
                    .as_ref()
                    .is_some_and(|paths| paths.iter().any(|(id, _)| *id == tree))
                {
                    reactor.restrict();
                }
                reactor
            });
        }
        self.rebuild_members();
        self.start_pending_reload(cx);
        for path in self.roots.keys() {
            if self.should_import(path) {
                self.queue
                    .entry(path.clone())
                    .or_insert(ImportReason::Automatic);
            }
        }
        self.next(cx);
        cx.notify();
    }

    fn reject_pending(&mut self, error: ReloadError) {
        if let Some(reload) = self.pending_reload.take() {
            reload.finish(Err(error));
        }
    }

    fn start_pending_reload(&mut self, cx: &mut Context<Self>) {
        let Some(reload) = self.pending_reload.take() else {
            return;
        };
        if reload.result.is_canceled() {
            return;
        }
        if self.job.is_some() || !self.queue.is_empty() {
            reload.finish(Err(ReloadError::Busy));
            return;
        }
        if !reload.target.current(self, cx) {
            reload.finish(Err(ReloadError::Changed));
            return;
        }
        self.sync(&reload.target.directory, cx);
        if let Some(job) = &mut self.job {
            job.reload = Some(reload);
        } else {
            reload.finish(Err(ReloadError::Changed));
        }
    }

    fn next(&mut self, cx: &mut Context<Self>) {
        while self.job.is_none()
            && let Some((directory, reason)) = self.queue.pop_first()
        {
            match reason {
                ImportReason::Automatic if self.should_import(&directory) => {
                    self.start(&directory, Operation::Import, cx)
                }
                ImportReason::Requested(tree)
                    if !self.members.contains(&directory)
                        && !self.waiting_for_parent(&directory)
                        && self.get(&directory).is_some_and(|root| {
                            root.worktree == tree && root.status != MavenStatus::Restricted
                        }) =>
                {
                    self.sync(&directory, cx)
                }
                _ => {}
            }
        }
    }

    pub fn sync_all(&mut self, changed_only: bool, cx: &mut Context<Self>) {
        if self.job.is_some() || !self.enabled {
            return;
        }
        self.queue = self
            .roots()
            .filter(|root| {
                root.status != MavenStatus::Restricted && !self.excluded(&root.directory)
            })
            .filter(|root| !changed_only || root.stale || root.model.is_none())
            .map(|root| {
                (
                    root.directory.clone(),
                    ImportReason::Requested(root.worktree),
                )
            })
            .collect();
        self.next(cx);
    }

    pub fn sync(&mut self, directory: &Path, cx: &mut Context<Self>) {
        if self.job.is_none()
            && let Some(reactor) = self.roots.get_mut(directory)
        {
            reactor.auto_import_paused = false;
        }
        self.start(directory, Operation::Import, cx);
        if self.running() == Some(directory)
            && let Some(resumed) = &mut self.resumed_roots
        {
            resumed.insert(directory.to_owned());
        }
    }

    fn rebuild_members(&mut self) {
        self.members.clear();
        for reactor in self.roots.values() {
            let Some(model) = reactor.model.as_ref() else {
                continue;
            };
            let root = model.root_index(&reactor.directory);
            for (index, module) in model.modules.iter().enumerate() {
                let base = if root == Some(index) {
                    Some(reactor.directory.as_path())
                } else {
                    module.directory()
                };
                let Some(base) = base else { continue };
                for path in module.aggregated_directories(base) {
                    if path != reactor.directory
                        && path.starts_with(&reactor.directory)
                        && self
                            .roots
                            .get(&path)
                            .is_some_and(|item| item.worktree == reactor.worktree)
                    {
                        self.members.insert(path);
                    }
                }
            }
        }
    }

    pub fn run(
        &mut self,
        directory: &Path,
        module: Option<String>,
        goals: &str,
        cx: &mut Context<Self>,
    ) {
        if self.job.is_some() {
            return;
        }
        match runner::goals(goals) {
            Ok(goals) => self.start(directory, Operation::Run { module, goals }, cx),
            Err(error) => self.fail(directory, error.to_string(), cx),
        }
    }

    pub fn run_action(
        &mut self,
        directory: &Path,
        module: Option<String>,
        action: MavenAction<'_>,
        cx: &mut Context<Self>,
    ) {
        if self.job.is_some()
            || self.get(directory).is_none_or(|root| {
                (root.offline && matches!(action, MavenAction::Download { .. }))
                    || (root.stale && module.is_some())
            })
        {
            return;
        }
        let goals = match action.goals() {
            Ok(goals) => goals,
            Err(error) => return self.fail(directory, error.to_string(), cx),
        };
        self.start(directory, Operation::Run { module, goals }, cx);
        if let Some(job) = &mut self.job {
            job.refresh_after_success = action == MavenAction::GenerateSources;
        }
    }
    pub fn analyze_dependencies(&mut self, directory: &Path, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        let Some(base) = self
            .get(directory)
            .filter(|reactor| !reactor.stale)
            .and_then(|reactor| reactor.model.clone())
        else {
            self.fail(directory, "Sync before analyzing dependencies".into(), cx);
            return;
        };
        self.start(directory, Operation::Analyze { base }, cx);
    }

    /// Recheck the reactor identity both before a background read and before publishing it.
    pub fn analyzer_repository(
        &self,
        directory: &Path,
        model: &Arc<MavenModel>,
        cx: &mut App,
    ) -> Option<PathBuf> {
        let reactor = self.get(directory)?;
        if !self.enabled || reactor.stale || !Arc::ptr_eq(model, reactor.model.as_ref()?) {
            return None;
        }
        self.authorized_tree(directory, cx)?;
        self.processing_repository(reactor, reactor.worktree)
    }

    // The caller holds the trusted Project update. Re-entering Project
    // through authorized_tree here would borrow the same entity twice.
    pub(crate) fn processing_repository(
        &self,
        reactor: &MavenProject,
        tree: WorktreeId,
    ) -> Option<PathBuf> {
        if !self.enabled
            || reactor.stale
            || reactor.worktree != tree
            || matches!(reactor.status, MavenStatus::Restricted)
        {
            return None;
        }
        if let Some(repository) = &reactor.repository {
            return Some(repository.clone());
        }
        match self.config.local_repository.as_deref() {
            Some(path) => runner::configured_path(path).ok(),
            None => Some(paths::home_dir().join(".m2/repository")),
        }
    }

    pub fn describe_plugin(&mut self, directory: &Path, plugin: &str, cx: &mut Context<Self>) {
        let Some(base) = self
            .roots
            .get(directory)
            .filter(|reactor| !reactor.stale)
            .and_then(|reactor| reactor.model.clone())
        else {
            self.fail(directory, "Sync before loading plugin goals".to_owned(), cx);
            return;
        };
        if base
            .modules
            .iter()
            .any(|module| module.plugins.iter().any(|item| item.coordinate == plugin))
        {
            self.start(
                directory,
                Operation::Describe {
                    plugin: plugin.to_owned(),
                    base,
                },
                cx,
            );
        }
    }

    pub fn set_profile(
        &mut self,
        directory: &Path,
        profile: &str,
        active: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if self.job.is_some() || !runner::identifier(profile) {
            return;
        }
        if let Some(reactor) = self.roots.get_mut(directory) {
            if let Some(active) = active {
                reactor.profiles.insert(profile.to_owned(), active);
            } else {
                reactor.profiles.remove(profile);
            }
            reactor.stale = true;
            self.sync(directory, cx);
        }
    }

    pub fn reset_profiles(&mut self, directory: &Path, cx: &mut Context<Self>) {
        if self.job.is_some() || self.excluded(directory) {
            return;
        }
        if let Some(reactor) = self.roots.get_mut(directory)
            && reactor.status != MavenStatus::Restricted
            && !reactor.profiles.is_empty()
        {
            reactor.profiles.clear();
            reactor.stale = true;
            self.sync(directory, cx);
        }
    }

    pub fn set_offline(&mut self, directory: &Path, offline: bool, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        if let Some(reactor) = self.roots.get_mut(directory) {
            reactor.offline = offline;
            reactor.stale = true;
            self.sync(directory, cx);
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.reject_pending(ReloadError::Cancelled);
        self.queue.clear();
        if let Some(job) = self.job.as_mut().filter(|job| !job.cancel_requested)
            && let Some(reload) = &mut job.reload
        {
            reload.cancelled = true;
        }
        if let Some(job) = self.job.as_ref().filter(|job| job.import)
            && let Some(reactor) = self.roots.get_mut(&job.directory)
        {
            reactor.auto_import_paused = true;
        }
        self.abort();
        cx.notify();
    }
    fn abort(&mut self) {
        if let Some(job) = &mut self.job {
            self.queue.remove(&job.directory);
            job.cancel_requested = true;
            job.cancel.close();
            if let Some(reactor) = self.roots.get_mut(&job.directory) {
                reactor.status = MavenStatus::Cancelled;
                reactor.stale |= job.import;
            }
        }
    }
    fn fail(&mut self, directory: &Path, message: String, cx: &mut Context<Self>) {
        if let Some(reactor) = self.roots.get_mut(directory) {
            reactor.line(message.clone());
            reactor.status = MavenStatus::Failed(message);
            cx.notify();
        }
    }

    fn authorized_tree(&self, directory: &Path, cx: &mut App) -> Option<Entity<Worktree>> {
        if self.excluded(directory) {
            return None;
        }
        let project = self.project.upgrade()?;
        let project = project.read(cx);
        if !project.is_local() || project.is_shared() {
            return None;
        }
        let tree_id = self.roots.get(directory)?.worktree;
        let worktree = project.worktree_for_id(tree_id, cx)?;
        let tree = worktree.read(cx);
        if !tree.is_local()
            || tree.is_single_file()
            || !tree.is_visible()
            || !directory.starts_with(tree.abs_path())
        {
            return None;
        }
        let store = project.worktree_store();
        let trusted = TrustedWorktrees::try_get_global(cx)?;
        trusted
            .update(cx, |trusted, cx| trusted.can_trust(&store, tree_id, cx))
            .then_some(worktree)
    }

    fn start(&mut self, directory: &Path, operation: Operation, cx: &mut Context<Self>) {
        if self.job.is_some() || !self.enabled || self.excluded(directory) {
            return;
        }
        let Some(tree) = self.authorized_tree(directory, cx) else {
            if let Some(reactor) = self.roots.get_mut(directory) {
                reactor.restrict();
                cx.notify();
            }
            return;
        };
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let Some(reactor) = self.roots.get_mut(directory) else {
            return;
        };
        let import = matches!(operation, Operation::Import);
        if !import && reactor.requires_sync() {
            reactor.line(i18n::t("Sync before running a goal").to_owned());
            cx.notify();
            return;
        }
        if let Operation::Run {
            module: Some(module),
            ..
        } = &operation
            && (reactor.stale
                || !reactor.model.as_ref().is_some_and(|model| {
                    model
                        .modules
                        .iter()
                        .any(|entry| format!("{}:{}", entry.group_id, entry.artifact_id) == *module)
                }))
        {
            self.fail(
                directory,
                "Sync the reactor before running this module".into(),
                cx,
            );
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let (cancel, cancelled) = async_channel::bounded(1);
        let (output, messages) = async_channel::bounded(256);
        reactor.snapshot = None;
        self.job = Some(Job {
            worktree: reactor.worktree,
            description: matches!(operation, Operation::Describe { .. }),
            analyze: matches!(operation, Operation::Analyze { .. }),
            refresh_after_success: false,
            directory: directory.to_owned(),
            generation,
            cancel,
            cancel_requested: false,
            import,
            test_module: match &operation {
                Operation::Tests { request, .. } => Some(request.module.clone()),
                _ => None,
            },
            reload: None,
        });
        reactor.usage = None;
        reactor.console.clear();
        reactor.version = None;
        reactor.java_version = None;
        reactor.launcher = None;
        let runner = match &operation {
            Operation::Tests { request, .. } if request.retry().is_some() => Some("JUnit Platform"),
            Operation::Tests { request, .. } if request.integration => Some("Failsafe"),
            Operation::Tests { .. } => Some("Surefire"),
            _ => None,
        };
        reactor.status = match &operation {
            Operation::Import | Operation::Describe { .. } => MavenStatus::Syncing,
            Operation::Run { goals, .. } => MavenStatus::Running(goals.join(" ")),
            Operation::Tests { request, .. } if request.retry().is_some() => {
                MavenStatus::Running("test-compile → JUnit Platform".into())
            }
            Operation::Tests { request, .. } => MavenStatus::Running(request.goals().join(" ")),
            Operation::Analyze { .. } => {
                MavenStatus::Running("test-compile dependency:analyze-only".into())
            }
        };
        reactor.build = Some(MavenBuild {
            id: generation,
            started: Instant::now(),
            duration: None,
            goals: match &reactor.status {
                MavenStatus::Running(goals) => Some(goals.clone()),
                _ => None,
            },
            test_run: runner.is_some(),
            module: match &operation {
                Operation::Run { module, .. } => module.clone(),
                Operation::Tests { module, .. } => Some(module.clone()),
                _ => None,
            },
        });
        let config = reactor.execution_config(&self.config);
        let output_level = config.output_level.unwrap_or_default();
        let request = Request {
            worktree: tree.read(cx).abs_path(),
            directory: directory.to_owned(),
            java: self.java.clone(),
            excluded_roots: project.read(cx).local_java_roots(cx),
            config,
            offline: reactor.offline,
            profiles: reactor.profiles.clone(),
            operation,
        };
        let capture = if import {
            cache::Capture::new(project.read(cx), tree.read(cx).snapshot(), directory, cx)
        } else {
            None
        };
        let environment = project.read(cx).environment().clone();
        let environment = environment.update(cx, |environment, cx| {
            environment.worktree_environment(tree, cx)
        });
        // Resolving the shell environment may outlive the original authorization.
        let environment = cx.spawn(async move |store, cx| {
            let environment = environment.await.unwrap_or_default();
            store.upgrade()?.update(cx, |store, cx| {
                let job = store
                    .job
                    .as_ref()
                    .filter(|job| job.generation == generation && !job.cancel_requested)?;
                if job.reload.as_ref().is_some_and(|reload| {
                    reload.result.is_canceled() || !reload.target.current(store, cx)
                }) {
                    store.abort();
                    cx.notify();
                    return None;
                }
                Some(environment)
            })
        });
        let executor = cx.background_executor().clone();
        // Closing the cancellation channel also works when the entire Project is dropped.
        // Keep the worker alive long enough to reap its process tree before dropping reports.
        cx.background_spawn(async move {
            let mut publication = None;
            let result = if let Some(environment) = environment.await
                && !cancelled.is_closed()
            {
                let proof = capture.and_then(|capture| build_snapshot::optional(capture.begin()));
                let directory = request.directory.clone();
                let result = request
                    .execute(environment, &output, &cancelled, &executor)
                    .await;
                if let Some(proof) = proof
                    && let Ok(Completion::Model(model)) = &result
                    && !cancelled.is_closed()
                {
                    publication = build_snapshot::optional(cache::stage(proof, &directory, model))
                        .map(Box::new);
                }
                result
            } else {
                Err(anyhow::anyhow!("Maven operation cancelled"))
            };
            if output
                .send(Output::Finished(result, publication))
                .await
                .is_err()
            {
                log::debug!("Maven workspace closed");
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut usage = None;
            while let Ok(first) = messages.recv().await {
                let Some(store) = this.upgrade() else { break };
                let finished = store.update(cx, |store, cx| {
                    if store.testing.is_some()
                        && store
                            .job
                            .as_ref()
                            .is_some_and(|job| job.generation == generation)
                        && !store.current_test(cx)
                    {
                        store.abort();
                    }
                    let Some(job) = store
                        .job
                        .as_ref()
                        .filter(|job| job.generation == generation)
                    else {
                        return true;
                    };
                    // Dropping the receiver after a successful process exit also
                    // closes the channel. Only an explicit cancellation invalidates results.
                    let cancelled = job.cancel_requested
                        || store
                            .get(&job.directory)
                            .is_none_or(|root| root.worktree != job.worktree);
                    let mut cancelled = cancelled;
                    let mut finished = false;
                    let mut imported = false;
                    for message in std::iter::once(first)
                        .chain(std::iter::from_fn(|| messages.try_recv().ok()).take(255))
                    {
                        if !cancelled
                            && matches!(
                                message,
                                Output::Finished(..)
                                    | Output::ValidateTests(_)
                                    | Output::TestReady(_)
                            )
                            && store.authorized_tree(&job.directory, cx).is_none()
                        {
                            job.cancel.close();
                            if let Some(reactor) = store.roots.get_mut(&job.directory) {
                                reactor.restrict();
                            }
                            cancelled = true;
                        }
                        if !cancelled
                            && matches!(message, Output::Finished(..))
                            && let Some(reload) = &job.reload
                            && !reload.target.current(store, cx)
                        {
                            if let Some(reactor) = store.roots.get_mut(&job.directory) {
                                reactor.status = MavenStatus::Cancelled;
                                reactor.stale = true;
                            }
                            cancelled = true;
                        }
                        if cancelled {
                            if let Output::Finished(result, _) = message {
                                if let Err(error) = &result
                                    && error.to_string() != "Maven operation cancelled"
                                {
                                    log::warn!("Maven cleanup ended with an error");
                                    if let Some(reactor) = store.roots.get_mut(&job.directory)
                                        && reactor.status == MavenStatus::Cancelled
                                    {
                                        reactor.status = MavenStatus::Failed(error.to_string());
                                    }
                                }
                                if let Some(test) = store.testing.take() {
                                    test.finish(Err(result.err().unwrap_or_else(|| {
                                        anyhow::anyhow!("Maven operation cancelled")
                                    })));
                                }
                                finished = true;
                                break;
                            }
                            continue;
                        }
                        let Some(reactor) = store.roots.get_mut(&job.directory) else {
                            break;
                        };
                        match message {
                            Output::ValidateTests(validate) => {
                                if let Some(relation) = store
                                    .testing
                                    .as_ref()
                                    .and_then(|test| test.relation.clone())
                                {
                                    let owner = cx.weak_entity();
                                    test_run::validate_related_launch(
                                        store.project.clone(),
                                        relation,
                                        validate,
                                        move |cx| {
                                            owner
                                                .update(cx, |store, cx| {
                                                    store.job.as_ref().is_some_and(|job| {
                                                        job.generation == generation
                                                            && !job.cancel_requested
                                                            && store
                                                                .authorized_tree(&job.directory, cx)
                                                                .is_some()
                                                    }) && store.current_test(cx)
                                                })
                                                .unwrap_or(false)
                                        },
                                        cx,
                                    );
                                } else if store.testing.is_none()
                                    || validate.try_send(Ok(())).is_err()
                                {
                                    job.cancel.close();
                                    cancelled = true;
                                }
                            }
                            Output::TestReady(port) => {
                                if !store.testing.as_mut().is_some_and(|test| test.ready(port)) {
                                    job.cancel.close();
                                    cancelled = true;
                                }
                            }
                            Output::Usage(report) => usage = Some(report),
                            Output::Line(line) => {
                                if runner::visible(output_level, &line) {
                                    reactor.line(line);
                                }
                            }
                            Output::Repository(path) => reactor.repository = Some(path),
                            Output::Launcher(name) => reactor.launcher = Some(name),
                            Output::Version(version) => reactor.version = Some(version),
                            Output::Java(version) => {
                                if job.import || job.description {
                                    reactor.importer_java_version = Some(version.clone());
                                } else {
                                    reactor.runner_java_version = Some(version.clone());
                                }
                                reactor.java_version = Some(version);
                            }
                            Output::Finished(result, publication) => {
                                finished = true;
                                match result {
                                    Ok(Completion::Model(model)) => {
                                        imported = job.import
                                            && model.root_index(&job.directory).is_some();
                                        if imported {
                                            reactor.needs_sync = false;
                                        }
                                        if imported
                                            && let Some(publication) = publication
                                            && let Some(project) = store.project.upgrade()
                                        {
                                            publication.commit(project.read(cx), cx);
                                        }
                                        reactor.model = Some(model);
                                        reactor.revision += 1;
                                        reactor.stale = false;
                                        reactor.external_change = false;
                                        reactor.status = MavenStatus::Ready;
                                    }
                                    Ok(Completion::Done) => {
                                        if job.analyze && !reactor.stale {
                                            reactor.usage = usage.take();
                                        }
                                        reactor.status = MavenStatus::Succeeded;
                                    }
                                    Ok(Completion::Tests(mut report)) => {
                                        if store
                                            .testing
                                            .as_ref()
                                            .is_some_and(|test| test.awaiting_debug)
                                            && report.error.is_none()
                                        {
                                            report.success = false;
                                            report.error = Some(
                                                "Maven did not start a suspended test JVM".into(),
                                            );
                                        }
                                        reactor.status = if let Some(runner) = runner
                                            && let Some(outcome) = report.completed_outcome()
                                        {
                                            reactor.line(format!("{runner} · {}", outcome.label()));
                                            MavenStatus::Tested(outcome)
                                        } else {
                                            let error = report
                                                .error
                                                .clone()
                                                .unwrap_or_else(|| "Java tests failed".into());
                                            reactor.line(error.clone());
                                            MavenStatus::Failed(error)
                                        };
                                        if let Some(test) = store.testing.take() {
                                            test.finish(Ok(report));
                                        }
                                    }
                                    Err(error) => {
                                        reactor.stale |= job.import;
                                        reactor.auto_import_paused |= job.import;
                                        reactor.line(error.to_string());
                                        reactor.status = MavenStatus::Failed(error.to_string());
                                        if let Some(test) = store.testing.take() {
                                            test.finish(Err(error));
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                    if finished {
                        let refresh = (job.refresh_after_success
                            && !cancelled
                            && store
                                .get(&job.directory)
                                .is_some_and(|root| root.status == MavenStatus::Succeeded))
                        .then(|| job.directory.clone());
                        if let Some(build) = store
                            .roots
                            .get_mut(&job.directory)
                            .and_then(|root| root.build.as_mut())
                        {
                            build.duration = Some(build.started.elapsed());
                        }
                        let reload = store.job.take().and_then(|job| job.reload);
                        store.rebuild_members();
                        if let Some(reload) = reload {
                            let outcome = if reload.cancelled {
                                Err(ReloadError::Cancelled)
                            } else if cancelled || !reload.target.current(store, cx) {
                                Err(ReloadError::Changed)
                            } else if imported {
                                Ok(())
                            } else {
                                Err(ReloadError::Failed)
                            };
                            reload.finish(outcome);
                        }
                        if let Some(directory) = refresh {
                            store.sync(&directory, cx);
                        }
                        store.next(cx);
                    }
                    cx.notify();
                    finished
                });
                if finished {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests;
