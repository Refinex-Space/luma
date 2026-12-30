//! Immutable build-system facts from an explicit Gradle import. Java language
//! services can join by project directory, but are not required to run Gradle.
mod cache;
mod composite;
mod environment;
mod process;
mod runner;
mod testing;
pub use cache::{GradleSnapshot, GradleStructure};
pub use composite::IncludedBuild;
pub use environment::{GradleEnvironment, GradleSource};
pub use runner::GradleImport;
pub use testing::{GradleTestReport, GradleTestTarget, TestTask};

#[cfg(any(test, feature = "test-support"))]
pub fn fixture_directory() -> anyhow::Result<tempfile::TempDir> {
    runner::private_directory()
}

#[cfg(test)]
mod tests;

use crate::{
    Project, WorktreeId, build_snapshot,
    java_project::generated::Access,
    java_runtime::{self, JdkRole},
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Task};
use serde::Deserialize;
use settings::{SettingsFile, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use util::rel_path::RelPath;
use worktree::{PathChange, Snapshot, UpdatedEntriesSet};

#[derive(Debug)]
pub struct GradleProject {
    pub tree: WorktreeId,
    pub root: PathBuf,
    pub settings_file: Option<PathBuf>,
    pub included_builds: Vec<IncludedBuild>,
    pub catalog_files: Vec<PathBuf>,
    pub wrapper: bool,
    pub executable: PathBuf,
    pub gradle_version: String,
    pub launcher_jdk: Option<PathBuf>,
    pub project_sdk: Option<PathBuf>,
    pub jvm_home: PathBuf,
    pub jvm_version: u32,
    pub incomplete: bool,
    pub modules: Vec<Module>,
    pub test_tasks: Vec<TestTask>,
    origin: runner::Origin,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Module {
    #[serde(skip)]
    pub build_path: String,
    pub path: String,
    pub name: String,
    pub directory: PathBuf,
    pub parent: Option<String>,
    pub build_file: Option<PathBuf>,
    pub incomplete: bool,
    pub source_sets: Vec<SourceSet>,
    pub catalogs: Vec<CatalogEntry>,
    pub dependencies: Vec<Dependency>,
    pub tasks: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSet {
    pub name: String,
    pub test: bool,
    pub java: Vec<PathBuf>,
    pub resources: Vec<PathBuf>,
    pub classes: Vec<PathBuf>,
    pub compiler_home: Option<PathBuf>,
    pub compiler_version: Option<u32>,
    pub release: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct CatalogEntry {
    pub catalog: String,
    pub kind: String,
    pub alias: String,
    pub value: Option<String>,
    pub version: Option<String>,
    pub members: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependency {
    pub source_set: String,
    pub configuration: String,
    pub scope: String,
    pub test: bool,
    pub direct: bool,
    pub from: Option<String>,
    pub requested: String,
    pub selected: Option<String>,
    pub project: Option<String>,
    pub unresolved: bool,
    pub reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    schema: u32,
    #[serde(default = "composite::root_path")]
    build_path: String,
    #[serde(default)]
    included_builds: Vec<IncludedBuild>,
    gradle_version: String,
    jvm_home: PathBuf,
    jvm_version: u32,
    incomplete: bool,
    modules: Vec<Module>,
    #[serde(default)]
    test_tasks: Vec<TestTask>,
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| !matches!(part, Component::ParentDir | Component::CurDir))
        && path
            .to_str()
            .is_some_and(|s| s.len() <= 4096 && !s.contains(char::is_control))
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.contains(char::is_control)
}

fn segment(value: &str) -> bool {
    identifier(value)
        && !value.starts_with('-')
        && !matches!(value, "." | "..")
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

fn task_owner(task: &str) -> Option<&str> {
    let (owner, name) = task.rsplit_once(':')?;
    if !segment(name) || name == "lumaGradleModel" {
        return None;
    }
    Some(if owner.is_empty() { ":" } else { owner })
}

impl Report {
    fn validate(mut self, root: &Path) -> Result<Self> {
        let invalid = composite::invalid();
        let report = &mut self;
        let origins = std::iter::once((root, ":"))
            .chain(
                report
                    .included_builds
                    .iter()
                    .map(|member| (member.directory.as_path(), member.path.as_str())),
            )
            .collect::<BTreeMap<_, _>>();
        let paths = report
            .modules
            .iter()
            .map(|m| (m.path.clone(), m.build_path.clone()))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            paths.len() == report.modules.len() && paths.contains_key(":"),
            "{invalid}"
        );
        let mut directories = BTreeSet::new();
        for module in &mut report.modules {
            ensure!(
                absolute(&module.directory)
                    && module
                        .directory
                        .ancestors()
                        .find_map(|dir| origins.get(dir).copied())
                        == Some(module.build_path.as_str())
                    && directories.insert(&module.directory)
                    && identifier(&module.name),
                "{invalid}"
            );
            if module.path == module.build_path {
                ensure!(
                    module.parent.is_none()
                        && origins.get(module.directory.as_path()) == Some(&module.path.as_str()),
                    "{invalid}"
                );
            } else {
                let (parent, name) = module.path.rsplit_once(':').context(invalid)?;
                let parent = if parent.is_empty() { ":" } else { parent };
                ensure!(
                    module.path.starts_with(':')
                        && !module.path.starts_with("::")
                        && identifier(name)
                        && module.parent.as_deref() == Some(parent)
                        && paths.get(parent) == Some(&module.build_path),
                    "{invalid}"
                );
            }
            if let Some(file) = &module.build_file {
                ensure!(
                    file.parent() == Some(&module.directory) && absolute(file),
                    "{invalid}"
                );
            }
            let mut sets = BTreeMap::new();
            for set in &module.source_sets {
                ensure!(
                    identifier(&set.name)
                        && sets.insert(&set.name, set.test).is_none()
                        && set.compiler_home.as_deref().is_none_or(absolute)
                        && set
                            .java
                            .iter()
                            .chain(&set.resources)
                            .chain(&set.classes)
                            .all(|p| absolute(p)),
                    "{invalid}"
                );
            }
            for edge in &module.dependencies {
                ensure!(
                    match edge.scope.as_str() {
                        "configuration" => edge.source_set.is_empty() && !edge.test,
                        "compile" | "runtime" => sets.get(&edge.source_set) == Some(&edge.test),
                        _ => false,
                    } && identifier(&edge.configuration)
                        && identifier(&edge.requested)
                        && (!edge.unresolved || edge.selected.is_none())
                        && edge
                            .project
                            .as_ref()
                            .is_none_or(|target| paths.contains_key(target)
                                && edge.selected.as_ref() == Some(target))
                        && (!edge.direct || edge.from.as_deref() == Some(&module.path)),
                    "{invalid}"
                );
                module.incomplete |=
                    edge.unresolved || edge.selected.is_none() || edge.from.is_none();
            }
            // Do not offer task selectors or names that require command-line interpretation.
            module.tasks.retain(|task| {
                let safe = task_owner(task) == Some(module.path.as_str())
                    && task
                        .strip_prefix(':')
                        .is_some_and(|name| name.split(':').all(segment));
                module.incomplete |= !safe;
                safe
            });
            module.tasks.sort_unstable();
            module.tasks.dedup();
            report.incomplete |= module.incomplete;
        }
        report
            .modules
            .sort_by(|left, right| left.path.cmp(&right.path));
        Ok(self)
    }
}

impl GradleProject {
    pub fn module(&self, path: &str) -> Option<&Module> {
        let index = self
            .modules
            .binary_search_by(|module| module.path.as_str().cmp(path))
            .ok()?;
        self.modules.get(index)
    }

    pub fn module_for_directory(&self, directory: &Path) -> Option<&Module> {
        self.modules.iter().find(|m| m.directory == directory)
    }

    pub fn task_module(&self, task: &str) -> Option<&Module> {
        task_owner(task)
            .and_then(|name| self.module(name))
            .filter(|m| {
                m.tasks
                    .binary_search_by(|value| value.as_str().cmp(task))
                    .is_ok()
            })
    }

    fn has_task(&self, task: &str) -> bool {
        self.task_module(task).is_some()
    }

    fn can_open(&self, path: &Path) -> bool {
        self.settings_file.as_deref() == Some(path)
            || self
                .included_builds
                .iter()
                .any(|build| build.settings_file.as_deref() == Some(path))
            || self.catalog_files.iter().any(|file| file == path)
            || self
                .modules
                .iter()
                .any(|m| m.build_file.as_deref() == Some(path))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) launcher: Option<PathBuf>,
    sdk: Option<PathBuf>,
    pub(crate) installation: Option<PathBuf>,
}

impl Selection {
    pub(crate) fn new(worktree: &Path, root: &Path, cx: &App) -> Self {
        let settings = java_runtime::jdk_settings(cx);
        let selected = |role| java_runtime::resolve_jdk(&settings, worktree, None, role, None).home;
        let installation = cx
            .try_global::<SettingsStore>()
            .and_then(|store| store.get_content_for_file(SettingsFile::User))
            .and_then(|settings| settings.gradle_installations.as_ref())
            .and_then(|homes| homes.get(root.to_str()?))
            .map(PathBuf::from);
        Self {
            launcher: selected(JdkRole::Gradle),
            sdk: selected(JdkRole::Project),
            installation,
        }
    }
}

pub(crate) fn is_control(path: &Path) -> bool {
    // The first invocation creates a directory literally named ".gradle".
    // Watching it as a build script would cancel the import that created it.
    if path.components().any(|part| part.as_os_str() == ".gradle") {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
        || name.ends_with(".versions.toml")
        || matches!(
            name,
            "gradle.properties"
                | "gradle.lockfile"
                | "gradlew"
                | "gradlew.bat"
                | "gradle-wrapper.properties"
                | "gradle-wrapper.jar"
                | "gradle-daemon-jvm.properties"
                | "verification-metadata.xml"
        )
        || (path.extension().is_some_and(|ext| ext == "toml")
            && path.components().any(|part| part.as_os_str() == "gradle"))
        || path
            .ancestors()
            .any(|parent| parent.ends_with("buildSrc/src"))
}

struct ImportWatch {
    worktree: PathBuf,
    changed: BTreeMap<PathBuf, Option<runner::InputVersion>>,
}

impl ImportWatch {
    fn new(worktree: PathBuf) -> Self {
        Self {
            worktree,
            changed: BTreeMap::new(),
        }
    }

    fn record(&mut self, path: PathBuf, version: Option<runner::InputVersion>) {
        self.changed
            .entry(path)
            .and_modify(|seen| {
                if *seen != version {
                    *seen = None;
                }
            })
            .or_insert(version);
    }

    fn conflicts(&self, model: &GradleProject) -> bool {
        // A file-system notification for the version already hashed before
        // launch can arrive during a retry. Edits and removals always win.
        self.changed.iter().any(|(path, version)| {
            model.owns(path) && version.is_none_or(|observed| !model.origin.matches(path, observed))
        })
    }
}

struct Running {
    root: PathBuf,
    import: Option<ImportWatch>,
    revoke: async_channel::Sender<()>,
    worker: std::sync::Weak<()>,
}

struct Operation {
    revoke: async_channel::Sender<()>,
    cancelled: async_channel::Receiver<()>,
}

impl Drop for Operation {
    fn drop(&mut self) {
        self.revoke.close();
    }
}

#[derive(Default)]
pub(crate) struct State {
    projects: BTreeMap<PathBuf, Arc<GradleProject>>,
    running: BTreeMap<WorktreeId, Running>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.clear();
    }
}

impl State {
    pub(crate) fn clear(&mut self) {
        self.projects.clear();
        for running in self.running.values() {
            running.revoke.close();
        }
    }

    pub(crate) fn restrict_nested(&mut self, path: &Path) {
        let revoked = |model: &GradleProject| {
            model.owns(path)
                || model.root.starts_with(path)
                || model
                    .included_builds
                    .iter()
                    .any(|member| member.directory.starts_with(path))
        };
        for running in self.running.values() {
            if path.starts_with(&running.root)
                || running.root.starts_with(path)
                || running
                    .import
                    .as_ref()
                    .is_some_and(|watch| path.starts_with(&watch.worktree))
                || self
                    .projects
                    .get(&running.root)
                    .is_some_and(|model| revoked(model))
            {
                running.revoke.close();
            }
        }
        self.projects.retain(|_, model| !revoked(model));
    }

    fn cancel(&self, tree: WorktreeId) -> bool {
        self.running
            .get(&tree)
            .is_some_and(|running| running.revoke.close())
    }

    pub(crate) fn remove(&mut self, tree: WorktreeId) -> bool {
        let count = self.projects.len();
        self.projects.retain(|_, model| model.tree != tree);
        self.cancel(tree) || count != self.projects.len()
    }

    fn begin(&mut self, tree: WorktreeId, root: &Path) -> Result<(Operation, Arc<()>)> {
        self.running
            .retain(|_, operation| operation.worker.strong_count() > 0);
        ensure!(
            !self.running.contains_key(&tree),
            "{}",
            i18n::t("A Gradle operation is already running in this worktree.")
        );
        let worker = Arc::new(());
        let (revoke, cancelled) = async_channel::bounded(1);
        self.running.insert(
            tree,
            Running {
                root: root.to_path_buf(),
                import: None,
                revoke: revoke.clone(),
                worker: Arc::downgrade(&worker),
            },
        );
        Ok((Operation { revoke, cancelled }, worker))
    }

    fn begin_import(&mut self, scope: &Scope, root: &Path) -> Result<(Operation, Arc<()>)> {
        let resources = self.begin(scope.tree, root)?;
        let active = self.running.get_mut(&scope.tree).context(stale())?;
        active.import = Some(ImportWatch::new(scope.worktree.clone()));
        self.projects.remove(root);
        Ok(resources)
    }

    fn owner<'a>(&self, tree: &Snapshot, path: &'a Path, standalone: bool) -> Option<&'a Path> {
        path.ancestors()
            .take_while(|dir| dir.starts_with(tree.abs_path()))
            .find(|dir| {
                if self.projects.contains_key(*dir)
                    || self
                        .running
                        .get(&tree.id())
                        .is_some_and(|op| op.root == *dir)
                {
                    return true;
                }
                let Ok(relative) = dir.strip_prefix(tree.abs_path()) else {
                    return false;
                };
                let Ok(relative) = RelPath::new(relative, tree.path_style()) else {
                    return false;
                };
                runner::SETTINGS
                    .into_iter()
                    .chain(
                        runner::BUILD
                            .into_iter()
                            .filter(|_| standalone && !dir.ends_with("buildSrc")),
                    )
                    .any(|name| {
                        path == dir.join(name)
                            || RelPath::from_unix_str(name).is_ok_and(|name| {
                                tree.entry_for_path(&relative.join(name))
                                    .is_some_and(|entry| entry.is_file())
                            })
                    })
            })
    }

    fn affects(&self, tree: &Snapshot, root: &Path, path: &Path) -> bool {
        // A script outside an identifiable sibling build may be shared by
        // several builds. Gradle can load such scripts dynamically.
        path.starts_with(root)
            || self
                .projects
                .get(root)
                .is_some_and(|model| model.owns(path))
            || self
                .owner(tree, path, true)
                .is_none_or(|dir| root.starts_with(dir))
    }

    fn changed<'a>(
        &mut self,
        tree: &Snapshot,
        changes: impl Iterator<Item = (&'a Path, PathChange, Option<runner::InputVersion>)>,
    ) -> bool {
        let id = tree.id();
        let running = self.running.get(&id);
        if running.is_none() && !self.projects.values().any(|model| model.tree == id) {
            return false;
        }
        let mut invalid = BTreeSet::new();
        let mut cancelled = false;
        let mut observed = Vec::new();
        for (relative, change, version) in changes {
            if change == PathChange::Loaded {
                continue;
            }
            let removed = change == PathChange::Removed;
            let control = is_control(relative);
            if !control && !removed {
                continue;
            }
            let path = tree.abs_path().join(relative);
            if control && running.is_some_and(|active| active.import.is_some()) {
                observed.push((path.clone(), version));
            }
            let affects = |root: &Path| {
                (removed
                    && (root.starts_with(&path)
                        || path == root.join("gradle")
                        || path == root.join("gradle/wrapper")
                        || path == root.join("buildSrc")))
                    || (control && self.affects(tree, root, &path))
            };
            for model in self.projects.values().filter(|model| model.tree == id) {
                if affects(&model.root)
                    || (removed
                        && (model.module_for_directory(&path).is_some()
                            || model.included_builds.iter().any(|build| {
                                build.directory.starts_with(&path)
                                    || path == build.directory.join("gradle")
                                    || path == build.directory.join("gradle/wrapper")
                                    || path == build.directory.join("buildSrc")
                            })))
                {
                    invalid.insert(model.root.clone());
                }
            }
            if let Some(running) = running
                && (affects(&running.root) || invalid.contains(&running.root))
            {
                cancelled |= running.revoke.close();
            }
        }
        // A sibling can be configured before Gradle tells us it belongs to
        // this import. Delay the membership decision until all reports arrive.
        if let Some(active) = self.running.get_mut(&id)
            && let Some(watch) = &mut active.import
        {
            for (path, version) in observed {
                watch.record(path, version);
            }
            if watch.changed.len() > 16384 {
                cancelled |= active.revoke.close();
            }
        }
        for root in &invalid {
            self.projects.remove(root);
        }
        cancelled || !invalid.is_empty()
    }
}

struct Scope {
    tree: WorktreeId,
    worktree: PathBuf,
    trust: WorktreeTrustVersion,
    access: Access,
    files: Snapshot,
    dirty: BTreeSet<PathBuf>,
    roots: Vec<PathBuf>,
}

fn stale() -> &'static str {
    i18n::t("Gradle inputs changed. Save your files and refresh the build.")
}

impl Scope {
    fn refresh(&self, project: &Project, anchor: &Path, cx: &App) -> Result<Self> {
        let current = Self::new(project, anchor, cx)?;
        ensure!(
            self.tree == current.tree
                && self.worktree == current.worktree
                && self.trust == current.trust
                && self.roots == current.roots,
            "{}",
            stale()
        );
        Ok(current)
    }

    fn new(project: &Project, anchor: &Path, cx: &App) -> Result<Self> {
        let message = i18n::t("Gradle requires a trusted, local, unshared worktree.");
        ensure!(
            absolute(anchor) && project.is_local() && !project.is_shared(),
            "{message}"
        );
        let tree = project
            .find_project_path(anchor, cx)
            .context(message)?
            .worktree_id;
        let handle = project.worktree_for_id(tree, cx).context(message)?;
        let folder = handle.read(cx);
        ensure!(
            folder.is_local() && folder.is_visible() && !folder.is_single_file(),
            "{message}"
        );
        let worktree = folder.abs_path().to_path_buf();
        let store = TrustedWorktrees::try_get_global(cx).context(message)?;
        let trusted = |id| {
            store
                .read(cx)
                .worktree_trust_version(&project.worktree_store, id, cx)
        };
        let trust = trusted(tree).context(message)?;
        // Gradle configures sibling projects before selecting tasks.
        ensure!(
            project.visible_worktrees(cx).all(|other| {
                let other = other.read(cx);
                other.id() == tree
                    || !other.abs_path().starts_with(&worktree)
                    || trusted(other.id()).is_some()
            }),
            "{message}"
        );
        let access = Access::new(project, tree, cx).context(message)?;
        ensure!(anchor == worktree || access.allows(anchor), "{message}");
        let dirty = project
            .opened_buffers(cx)
            .iter()
            .filter_map(|buffer| {
                let document = buffer.read(cx);
                if !document.is_dirty() && !document.has_conflict() {
                    return None;
                }
                let path = document.file()?.as_local()?.abs_path(cx);
                path.strip_prefix(&worktree)
                    .is_ok_and(is_control)
                    .then_some(path)
            })
            .collect::<BTreeSet<_>>();
        ensure!(
            !dirty
                .iter()
                .any(|path| project.gradle.affects(folder, anchor, path)),
            "{}",
            stale()
        );
        Ok(Self {
            tree,
            worktree,
            trust,
            access,
            files: folder.snapshot(),
            dirty,
            roots: java_runtime::local_roots(&project.worktree_store, cx),
        })
    }
}

// Dropping the window must request cancellation while leaving the worker
// alive long enough to stop the launcher and its single-use Gradle daemon.
async fn supervise<T: Send + 'static>(
    worker: Arc<()>,
    work: impl Future<Output = Result<T>> + Send + 'static,
    cx: &gpui::AsyncApp,
) -> Result<T> {
    let (send, receive) = futures::channel::oneshot::channel();
    cx.background_spawn(async move {
        let result = work.await;
        drop(worker);
        if let Err(Err(error)) = send.send(result) {
            log::debug!("Cancelled Gradle operation finished: {error}");
        }
    })
    .detach();
    receive.await?
}

impl Project {
    pub(super) fn gradle_entries_changed(
        &mut self,
        tree: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &App,
    ) -> bool {
        let Some(handle) = self.worktree_for_id(tree, cx) else {
            return self.gradle.remove(tree);
        };
        let snapshot = handle.read(cx);
        let importing = self
            .gradle
            .running
            .get(&tree)
            .is_some_and(|active| active.import.is_some());
        self.gradle.changed(
            snapshot,
            changes.iter().map(|(path, _, change)| {
                let version = if importing
                    && *change == PathChange::Updated
                    && is_control(&path.as_std_path())
                {
                    snapshot
                        .entry_for_path(path)
                        .and_then(runner::InputVersion::entry)
                } else {
                    None
                };
                (path.as_std_path(), *change, version)
            }),
        )
    }

    pub(super) fn gradle_buffer_changed(
        &mut self,
        tree: WorktreeId,
        path: &Path,
        cx: &App,
    ) -> bool {
        if !is_control(path) {
            return false;
        }
        let Some(handle) = self.worktree_for_id(tree, cx) else {
            return self.gradle.remove(tree);
        };
        self.gradle.changed(
            handle.read(cx),
            std::iter::once((path, PathChange::Updated, None)),
        )
    }

    pub fn current_gradle_projects(&self, cx: &App) -> Vec<Arc<GradleProject>> {
        self.gradle
            .projects
            .values()
            .filter(|model| self.gradle_is_current(model, cx))
            .cloned()
            .collect()
    }

    /// An inactive import can still identify boundaries for the project tree.
    /// Only `gradle_is_current` can authorize using its module or source data.
    pub(crate) fn retained_gradle_projects(
        &self,
        tree: WorktreeId,
    ) -> impl Iterator<Item = &Arc<GradleProject>> {
        self.gradle
            .projects
            .values()
            .filter(move |model| model.tree == tree)
    }

    pub fn gradle_projects_for_path(&self, path: &Path) -> Vec<&Arc<GradleProject>> {
        let mut deepest: Option<&Path> = None;
        let mut candidates = Vec::new();
        for model in self.gradle.projects.values() {
            for directory in std::iter::once(model.root.as_path()).chain(
                model
                    .included_builds
                    .iter()
                    .map(|member| member.directory.as_path()),
            ) {
                if !path.starts_with(directory) {
                    continue;
                }
                if let Some(previous) = deepest {
                    if !directory.starts_with(previous) {
                        continue;
                    }
                    if previous != directory {
                        candidates.clear();
                    }
                }
                deepest = Some(directory);
                candidates.push(model);
            }
        }
        candidates
    }

    pub fn gradle_project_for_path(&self, path: &Path) -> Option<&Arc<GradleProject>> {
        match self.gradle_projects_for_path(path).as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    pub fn gradle_is_current(&self, model: &Arc<GradleProject>, cx: &App) -> bool {
        self.is_local()
            && !self.is_shared()
            && self
                .gradle
                .projects
                .get(&model.root)
                .is_some_and(|current| Arc::ptr_eq(model, current))
            && self.worktree_for_id(model.tree, cx).is_some_and(|tree| {
                let tree = tree.read(cx);
                tree.is_visible()
                    && tree.is_local()
                    && tree.abs_path().as_ref() == model.origin.worktree
                    && Selection::new(&model.origin.worktree, &model.root, cx)
                        == model.origin.selection
            })
    }

    fn gradle_scope(&self, request: &GradleImport, cx: &mut App) -> Result<Scope> {
        let scope = Scope::new(self, &request.root, cx)?;
        ensure!(
            scope.tree == request.tree
                && scope.worktree == request.origin.worktree
                && Some(scope.trust) == request.origin.trust
                && Selection::new(&scope.worktree, &request.root, cx) == request.origin.selection,
            "{}",
            stale()
        );
        Ok(scope)
    }

    pub(crate) fn gradle_processor_data(
        &mut self,
        request: Arc<GradleImport>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<u8>>> {
        cx.spawn(async move |project, cx| {
            let (scope, operation, worker) = project.update(cx, |p, cx| {
                let scope = p.gradle_scope(&request, cx)?;
                let (operation, worker) = p.gradle.begin(scope.tree, &request.root)?;
                anyhow::Ok((scope, operation, worker))
            })??;
            let executor = cx.background_executor().clone();
            let cancelled = operation.cancelled.clone();
            let build = request.clone();
            let bytes = supervise(
                worker,
                async move {
                    let (bytes, _directory) = runner::export(
                        &scope,
                        &build,
                        runner::Export::Processors,
                        cancelled,
                        executor,
                    )
                    .await?;
                    build.recheck(&scope)?;
                    anyhow::Ok(bytes)
                },
                cx,
            )
            .await?;
            project.update(cx, |p, cx| {
                p.gradle_scope(&request, cx)?;
                ensure!(!operation.cancelled.is_closed(), "{}", stale());
                Ok(bytes)
            })?
        })
    }

    /// Only call after confirming execution of this specific build and launcher.
    pub fn import_prepared_gradle(
        &mut self,
        request: Arc<GradleImport>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<GradleProject>>> {
        cx.spawn(async move |project, cx| {
            let (scope, operation, worker) = project.update(cx, |p, cx| {
                let scope = p.gradle_scope(&request, cx)?;
                let (operation, worker) = p.gradle.begin_import(&scope, &request.root)?;
                cx.notify();
                anyhow::Ok((scope, operation, worker))
            })??;
            let scan = cx.update(|cx| {
                let project = project.upgrade().context(stale())?;
                anyhow::Ok(composite::prepare_inputs(&project, scope.tree, cx))
            })?;
            use futures::FutureExt as _;
            let complete = futures::select_biased! {
                _ = operation.cancelled.recv().fuse() => anyhow::bail!("{}", i18n::t("Gradle operation cancelled.")),
                result = scan.fuse() => result?,
            };
            ensure!(complete && !operation.cancelled.is_closed(), "{}", stale());
            let (scope, owner) = project.update(cx, |project, cx| {
                let scope = project.gradle_scope(&request, cx)?;
                let owner = build_snapshot::Owner::capture(project, scope.tree, cx);
                anyhow::Ok((scope, owner))
            })??;
            let executor = cx.background_executor().clone();
            let cancelled = operation.cancelled.clone();
            let (result, publication) = supervise(
                worker,
                async move {
                    let model = runner::import(scope, Arc::unwrap_or_clone(request), cancelled, executor).await?;
                    let publication = owner.and_then(|owner| build_snapshot::optional(cache::stage(&owner, &model)));
                    Ok((Arc::new(model), publication))
                },
                cx,
            )
            .await?;
            project.update(cx, |project, cx| {
                let scope = Scope::new(project, &result.root, cx)?;
                let active = project
                    .gradle
                    .running
                    .get_mut(&result.tree)
                    .context(stale())?;
                ensure!(active.revoke.same_channel(&operation.revoke), "{}", stale());
                let watch = active.import.take().context(stale())?;
                ensure!(
                    !watch.conflicts(&result) && !scope.dirty.iter().any(|path|result.owns(path))
                        && !operation.cancelled.is_closed()
                        && scope.tree == result.tree
                        && scope.worktree == result.origin.worktree
                        && Some(scope.trust) == result.origin.trust
                        && Selection::new(&scope.worktree, &result.root, cx)
                            == result.origin.selection,
                    "{}",
                    stale()
                );
                project
                    .gradle
                    .projects
                    .insert(result.root.clone(), result.clone());
                if let Some(publication) = publication {
                    publication.commit(project, cx);
                }
                cx.notify();
                Ok(result)
            })?
        })
    }

    pub fn cancel_gradle(&mut self, anchor: &Path, cx: &mut Context<Self>) -> bool {
        if !absolute(anchor) {
            return false;
        }
        let Some(tree) = self
            .find_project_path(anchor, cx)
            .and_then(|path| self.worktree_for_id(path.worktree_id, cx))
        else {
            return false;
        };
        let tree = tree.read(cx);
        self.gradle.running.get(&tree.id()).is_some_and(|running| {
            let discovered = || self.gradle.owner(tree, anchor, false) == Some(&running.root);
            let owner = if running.import.is_some() {
                // The previous model has been removed. Its enclosing build
                // cannot claim a file while this more specific root imports.
                discovered()
            } else {
                self.gradle_project_for_path(anchor)
                    .map_or_else(discovered, |model| model.root == running.root)
            };
            (anchor == running.root || owner) && running.revoke.close()
        })
    }

    /// A task must be selected from the exact report that was confirmed.
    pub fn run_gradle_task(
        &mut self,
        model: Arc<GradleProject>,
        task: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        cx.spawn(async move |project, cx| {
            let (scope, operation, worker) = project.update(cx, |project, cx| {
                ensure!(
                    project.gradle_is_current(&model, cx) && model.has_task(&task),
                    "{}",
                    stale()
                );
                let scope = Scope::new(project, &model.root, cx)?;
                ensure!(scope.tree == model.tree, "{}", stale());
                let (operation, worker) = project.gradle.begin(model.tree, &model.root)?;
                anyhow::Ok((scope, operation, worker))
            })??;
            let executor = cx.background_executor().clone();
            let snapshot = model.clone();
            let signal = operation.cancelled.clone();
            supervise(
                worker,
                async move { runner::run(scope, &snapshot, task, signal, executor).await },
                cx,
            )
            .await?;
            project.update(cx, |project, cx| {
                ensure!(
                    !operation.cancelled.is_closed() && project.gradle_is_current(&model, cx),
                    "{}",
                    stale()
                );
                Ok(())
            })?
        })
    }

    pub fn open_gradle_file(
        &mut self,
        model: Arc<GradleProject>,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        cx.spawn(async move |project, cx| {
            let validate = |project: &Project, cx: &mut App| {
                let scope = Scope::new(project, &model.root, cx)?;
                ensure!(
                    project.gradle_is_current(&model, cx)
                        && model.tree == scope.tree
                        && model.can_open(&path)
                        && scope.access.allows(&path),
                    "{}",
                    stale()
                );
                anyhow::Ok(())
            };
            project.update(cx, |p, cx| validate(p, cx))??;
            let check = path.clone();
            cx.background_spawn(async move { runner::check_file(&check) })
                .await?;
            let document = project
                .update(cx, |p, cx| {
                    validate(p, cx)?;
                    anyhow::Ok(p.open_local_buffer(&path, cx))
                })??
                .await?;
            project.update(cx, |p, cx| {
                validate(p, cx)?;
                let buffer = document.read(cx);
                ensure!(
                    buffer.file().is_some_and(|file| !file.is_private()
                        && file
                            .as_local()
                            .is_some_and(|target| target.abs_path(cx) == path)),
                    "{}",
                    stale()
                );
                let start = buffer.anchor_before(0usize);
                Ok(crate::Location {
                    buffer: document.clone(),
                    range: start..start,
                })
            })?
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn replay_gradle_composite_for_test(
        &mut self,
        root: PathBuf,
        directory: &Path,
        cx: &mut Context<Self>,
    ) -> Result<Arc<GradleProject>> {
        let scope = Scope::new(self, &root, cx)?;
        let allowed = composite::participants(&scope, &root)?;
        let bytes = runner::report_bytes(&directory.join("report.json"))?;
        let report = Report::load(&root, &bytes, directory, &allowed)?;
        let selection = Selection::new(&scope.worktree, &root, cx);
        let mut model = runner::sample_model(scope.tree, root, selection, report)?;
        model.origin.worktree = scope.worktree;
        let model = Arc::new(model);
        self.gradle
            .projects
            .insert(model.root.clone(), model.clone());
        cx.notify();
        Ok(model)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_gradle_project_for_test(
        &mut self,
        tree: WorktreeId,
        root: PathBuf,
        report: &[u8],
        cx: &mut Context<Self>,
    ) -> Result<Arc<GradleProject>> {
        let worktree = self
            .worktree_for_id(tree, cx)
            .context(stale())?
            .read(cx)
            .abs_path();
        let selection = Selection::new(&worktree, &root, cx);
        let mut model = runner::sample(tree, root, selection, report)?;
        model.origin.worktree = worktree.to_path_buf();
        let model = Arc::new(model);
        self.gradle
            .projects
            .insert(model.root.clone(), model.clone());
        cx.notify();
        Ok(model)
    }
}
