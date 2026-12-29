//! Immutable build-system facts from an explicit Gradle import. Java language
//! services can join by project directory, but are not required to run Gradle.
mod process;
mod runner;
mod testing;
pub use runner::GradleImport;
pub use testing::{GradleTestReport, GradleTestTarget, TestTask};

#[cfg(any(test, feature = "test-support"))]
pub fn fixture_directory() -> anyhow::Result<tempfile::TempDir> {
    runner::private_directory()
}

#[cfg(test)]
mod tests;

use crate::{
    Project, WorktreeId,
    java_project::generated::Access,
    java_runtime::{self, JdkRole},
    trusted_worktrees::TrustedWorktrees,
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
use worktree::{PathChange, UpdatedEntriesSet};

#[derive(Debug)]
pub struct GradleProject {
    pub tree: WorktreeId,
    pub root: PathBuf,
    pub settings_file: Option<PathBuf>,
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
    if !segment(name) || task == ":lumaGradleModel" {
        return None;
    }
    Some(if owner.is_empty() { ":" } else { owner })
}

impl Report {
    fn parse(data: &[u8], root: &Path) -> Result<Self> {
        let invalid = i18n::t("Invalid Gradle report. Check project paths and refresh.");
        ensure!(
            data.len() <= runner::REPORT_LIMIT && absolute(root),
            "{invalid}"
        );
        let mut report: Self = serde_json::from_slice(data).ok().context(invalid)?;
        ensure!(
            report.schema == 1
                && (1..=4096).contains(&report.modules.len())
                && absolute(&report.jvm_home)
                && report.jvm_version > 0
                && identifier(&report.gradle_version),
            "{invalid}"
        );
        let paths = report
            .modules
            .iter()
            .map(|m| m.path.clone())
            .collect::<BTreeSet<_>>();
        ensure!(
            paths.len() == report.modules.len() && paths.contains(":"),
            "{invalid}"
        );
        let mut directories = BTreeSet::new();
        for module in &mut report.modules {
            ensure!(
                absolute(&module.directory)
                    && module.directory.starts_with(root)
                    && directories.insert(&module.directory)
                    && identifier(&module.name),
                "{invalid}"
            );
            if module.path == ":" {
                ensure!(
                    module.parent.is_none() && module.directory == root,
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
                        && paths.contains(parent),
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
                            .is_none_or(|target| paths.contains(target)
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
        Ok(report)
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

    fn has_task(&self, task: &str) -> bool {
        task_owner(task)
            .and_then(|name| self.module(name))
            .is_some_and(|m| {
                m.tasks
                    .binary_search_by(|value| value.as_str().cmp(task))
                    .is_ok()
            })
    }

    fn can_open(&self, path: &Path) -> bool {
        self.settings_file.as_deref() == Some(path)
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

struct Running {
    root: PathBuf,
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
        self.projects.retain(|root, _| !path.starts_with(root));
        for running in self
            .running
            .values()
            .filter(|op| path.starts_with(&op.root))
        {
            running.revoke.close();
        }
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
                revoke: revoke.clone(),
                worker: Arc::downgrade(&worker),
            },
        );
        Ok((Operation { revoke, cancelled }, worker))
    }

    pub(crate) fn changed(&mut self, tree: WorktreeId, changes: &UpdatedEntriesSet) -> bool {
        if !self.running.contains_key(&tree) && !self.projects.values().any(|m| m.tree == tree) {
            return false;
        }
        changes.iter().any(|(path, _, change)| {
            *change != PathChange::Loaded && is_control(Path::new(path.as_unix_str()))
        }) && self.remove(tree)
    }
}

struct Scope {
    tree: WorktreeId,
    worktree: PathBuf,
    access: Access,
    roots: Vec<PathBuf>,
}

fn stale() -> &'static str {
    i18n::t("Gradle inputs changed. Save your files and refresh the build.")
}

impl Scope {
    fn new(project: &Project, anchor: &Path, cx: &mut App) -> Result<Self> {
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
        let trust = TrustedWorktrees::try_get_global(cx).context(message)?;
        // Gradle configures sibling projects before selecting tasks.
        let nested = project
            .visible_worktrees(cx)
            .filter_map(|other| {
                let other = other.read(cx);
                (other.id() != tree && other.abs_path().starts_with(&worktree))
                    .then_some(other.id())
            })
            .collect::<Vec<_>>();
        ensure!(
            trust.update(cx, |store, cx| store.can_trust(
                &project.worktree_store,
                tree,
                cx
            ) && nested
                .into_iter()
                .all(|id| store.can_trust(&project.worktree_store, id, cx))),
            "{message}"
        );
        let access = Access::new(project, tree, cx).context(message)?;
        ensure!(anchor == worktree || access.allows(anchor), "{message}");
        ensure!(
            !project.opened_buffers(cx).iter().any(|buffer| {
                let document = buffer.read(cx);
                (document.is_dirty() || document.has_conflict())
                    && document
                        .file()
                        .and_then(|file| file.as_local())
                        .is_some_and(|file| {
                            let path = file.abs_path(cx);
                            path.starts_with(&worktree) && is_control(&path)
                        })
            }),
            "{}",
            stale()
        );
        Ok(Self {
            tree,
            worktree,
            access,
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

    pub fn gradle_project_for_path(&self, path: &Path) -> Option<&Arc<GradleProject>> {
        path.ancestors()
            .find_map(|path| self.gradle.projects.get(path))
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

    /// Resolves the build root and executable without invoking project code.
    pub fn prepare_gradle_import(
        &mut self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<GradleImport>>> {
        cx.spawn(async move |project, cx| {
            let scope = project.update(cx, |p, cx| Scope::new(p, &anchor, cx))??;
            let tree = scope.tree;
            let (anchor, root) = cx
                .background_spawn(async move {
                    let root = runner::discover(&anchor, &scope)?;
                    anyhow::Ok((anchor, root))
                })
                .await?;
            let (scope, selection) = project.update(cx, |p, cx| {
                let scope = Scope::new(p, &root, cx)?;
                ensure!(scope.tree == tree, "{}", stale());
                let selection = Selection::new(&scope.worktree, &root, cx);
                anyhow::Ok((scope, selection))
            })??;
            cx.background_spawn(async move {
                GradleImport::identify(&scope, anchor, root, selection).map(Arc::new)
            })
            .await
        })
    }

    fn gradle_scope(&self, request: &GradleImport, cx: &mut App) -> Result<Scope> {
        let scope = Scope::new(self, &request.root, cx)?;
        ensure!(
            scope.tree == request.tree
                && scope.worktree == request.origin.worktree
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
                    let bytes = runner::export(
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
                let (operation, worker) = p.gradle.begin(scope.tree, &request.root)?;
                p.gradle.projects.remove(&request.root);
                cx.notify();
                anyhow::Ok((scope, operation, worker))
            })??;
            let executor = cx.background_executor().clone();
            let cancelled = operation.cancelled.clone();
            let result = supervise(
                worker,
                async move {
                    runner::import(scope, Arc::unwrap_or_clone(request), cancelled, executor)
                        .await
                        .map(Arc::new)
                },
                cx,
            )
            .await?;
            project.update(cx, |project, cx| {
                let scope = Scope::new(project, &result.root, cx)?;
                ensure!(
                    !operation.cancelled.is_closed()
                        && scope.tree == result.tree
                        && scope.worktree == result.origin.worktree
                        && Selection::new(&scope.worktree, &result.root, cx)
                            == result.origin.selection,
                    "{}",
                    stale()
                );
                project
                    .gradle
                    .projects
                    .insert(result.root.clone(), result.clone());
                cx.notify();
                Ok(result)
            })?
        })
    }

    pub fn cancel_gradle(&mut self, anchor: &Path, cx: &mut Context<Self>) -> bool {
        self.find_project_path(anchor, cx)
            .is_some_and(|path| self.gradle.cancel(path.worktree_id))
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
                let scope = Scope::new(project, &path, cx)?;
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
    pub fn set_gradle_project_for_test(
        &mut self,
        tree: WorktreeId,
        root: PathBuf,
        report: &[u8],
        cx: &mut Context<Self>,
    ) -> Result<Arc<GradleProject>> {
        let selection = Selection::new(&root, &root, cx);
        let model = Arc::new(runner::sample(tree, root, selection, report)?);
        self.gradle
            .projects
            .insert(model.root.clone(), model.clone());
        cx.notify();
        Ok(model)
    }
}
