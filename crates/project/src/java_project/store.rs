use super::{JavaImportProgress, JavaProjectKind, JavaProjectSnapshot, jdt};
use crate::{
    Project, ProjectPath,
    java_runtime::JDTLS,
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, ensure};
use gpui::{App, AppContext as _, Context, Task};
use lsp::{LanguageServer, LanguageServerId};
use serde_json::Value;
use settings::WorktreeId;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};
use util::rel_path::RelPath;
use worktree::{PathChange, UpdatedEntriesSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavaImportStatus {
    Loading,
    Ready,
    AwaitingBuildSync,
    Failed(String),
    Restricted,
}

/// Generated sources may change without a classpath import. Compare the whole
/// version before consuming a result, even when the source buffer is untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JavaSemanticVersion {
    pub tree: WorktreeId,
    pub server: LanguageServerId,
    session: u64,
    pub import: u64,
    pub generated: u64,
}

impl serde::Serialize for JavaSemanticVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(
            &(
                self.tree,
                self.server.0,
                self.session,
                self.import,
                self.generated,
            ),
            serializer,
        )
    }
}

/// A failed import can retain a snapshot for inspection. It cannot certify a new query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum JavaSemanticState {
    Untracked,
    Loading,
    AwaitingBuildSync,
    Restricted,
    Ambiguous,
    Failed,
    Ready(JavaSemanticVersion),
}

pub struct JavaProjectState {
    tree: WorktreeId,
    session: u64,
    status: JavaImportStatus,
    progress: Option<JavaImportProgress>,
    snapshot: Option<Arc<JavaProjectSnapshot>>,
    // Retain JDT's inputs separately. A clean build or a new profile must
    // be able to remove roots previously contributed by the build adapter.
    imported: Option<Arc<JavaProjectSnapshot>>,
    jdt: Option<Arc<JavaProjectSnapshot>>,
    gradle: Option<Arc<[u8]>>,
    generated_revision: u64,
    generated_watch: Option<Task<()>>,
    pub(super) generated_cache: super::generated::Cache,
    pub(super) generated_retry: BTreeSet<PathBuf>,
    held_roots: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    root: Arc<Path>,
    server: Weak<LanguageServer>,
    _notifications: [lsp::Subscription; 2],
    task: Option<Task<()>>,
    generation: u64,
    pending: Option<BTreeSet<PathBuf>>,
    awaiting_sync: BTreeSet<PathBuf>,
    deleted: BTreeSet<PathBuf>,
    default_sdk: Option<PathBuf>,
    reimport: Weak<Reimport>,
    confirmed_reload: bool,
}

impl JavaProjectState {
    pub(crate) fn semantic_state(&self, server: LanguageServerId) -> JavaSemanticState {
        match self.status() {
            JavaImportStatus::Loading => JavaSemanticState::Loading,
            JavaImportStatus::AwaitingBuildSync => JavaSemanticState::AwaitingBuildSync,
            JavaImportStatus::Restricted => JavaSemanticState::Restricted,
            JavaImportStatus::Failed(_) => JavaSemanticState::Failed,
            JavaImportStatus::Ready => {
                let Some(snapshot) = self.snapshot() else {
                    return JavaSemanticState::Failed;
                };
                JavaSemanticState::Ready(JavaSemanticVersion {
                    tree: self.tree,
                    server,
                    session: self.session,
                    import: snapshot.revision,
                    generated: self.generated_revision,
                })
            }
        }
    }

    pub fn generated_revision(&self) -> u64 {
        self.generated_revision
    }

    pub(super) fn deliver_generated(
        &mut self,
        cache: super::generated::Cache,
        delta: &[lsp::FileEvent],
        mut send: impl FnMut(lsp::DidChangeWatchedFilesParams) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !delta.is_empty() || !self.generated_retry.is_empty() {
            self.generated_revision += 1;
        }
        for (sent, batch) in delta.chunks(512).enumerate() {
            if let Err(error) = send(lsp::DidChangeWatchedFilesParams {
                changes: batch.to_vec(),
            }) {
                // Retain only acknowledged work, including same-stamp changes.
                super::generated::acknowledge(
                    &mut self.generated_cache,
                    &cache,
                    &delta[..sent * 512],
                );
                self.generated_retry.extend(
                    delta
                        .iter()
                        .filter_map(|event| event.uri.to_file_path().ok()),
                );
                self.generated_watch = None;
                self.generation += 1;
                self.task = None;
                self.progress = None;
                self.status =
                    JavaImportStatus::Failed("Could not refresh JDT generated sources".into());
                return Err(error);
            }
        }
        self.generated_cache = cache;
        self.generated_retry.clear();
        Ok(())
    }

    pub fn import_progress(&self) -> Option<JavaImportProgress> {
        self.progress
    }

    pub fn status(&self) -> &JavaImportStatus {
        if self.status == JavaImportStatus::Ready && !self.generated_retry.is_empty() {
            &JavaImportStatus::Loading
        } else {
            &self.status
        }
    }

    /// The last successful import can still be inspected after a failed refresh.
    pub fn snapshot(&self) -> Option<&Arc<JavaProjectSnapshot>> {
        self.snapshot.as_ref()
    }

    pub fn awaiting_build_sync(&self) -> &BTreeSet<PathBuf> {
        &self.awaiting_sync
    }

    fn restrict(&mut self) {
        self.progress = None;
        self.generation += 1;
        self.task = None;
        self.snapshot = None;
        self.imported = None;
        self.jdt = None;
        self.gradle = None;
        self.generated_watch = None;
        self.generated_cache.clear();
        self.generated_retry.clear();
        self.held_roots.clear();
        self.generated_revision += 1;
        self.pending = None;
        self.awaiting_sync.clear();
        self.deleted.clear();
        self.status = JavaImportStatus::Restricted;
    }
}

#[derive(Default)]
pub(crate) struct JavaProjects {
    next_session: u64,
    source_revisions: BTreeMap<WorktreeId, u64>,
    pub(super) servers: BTreeMap<LanguageServerId, JavaProjectState>,
    protected: BTreeMap<WorktreeId, BTreeSet<PathBuf>>,
    markers: BTreeMap<WorktreeId, BTreeSet<Arc<RelPath>>>,
}

impl JavaProjects {
    pub(crate) fn is_source_input(path: &RelPath) -> bool {
        path.extension() == Some("java")
            || path.file_name() == Some("pom.xml")
            || matches!(
                path.as_unix_str(),
                ".mvn/extensions.xml" | ".mvn/maven.config" | ".mvn/jvm.config"
            )
    }

    pub(crate) fn source_changed(&mut self, tree: WorktreeId) {
        *self.source_revisions.entry(tree).or_default() += 1;
    }

    pub(super) fn source_revision(&self, tree: WorktreeId) -> u64 {
        self.source_revisions
            .get(&tree)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn remove_worktree(&mut self, id: WorktreeId) {
        self.source_revisions.remove(&id);
        self.servers.retain(|_, state| state.tree != id);
        self.markers.remove(&id);
    }

    pub(crate) fn remove_server(&mut self, server_id: LanguageServerId) {
        self.servers.remove(&server_id);
    }
}

const GRADLE_MANIFESTS: [&str; 4] = [
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
];

fn is_project_marker(path: &RelPath) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let directory = path.parent().unwrap_or(RelPath::empty());
    // A Java helper bundled with a tool is common in non-Java repositories.
    let source =
        name.ends_with(".java") && (directory.is_empty() || path.as_unix_str().starts_with("src/"));
    (source || matches!(name, "pom.xml" | ".classpath") || GRADLE_MANIFESTS.contains(&name))
        && super::is_project_directory(directory.as_std_path())
}

pub(super) enum ProjectEvent {}
impl lsp::notification::Notification for ProjectEvent {
    type Params = Value;
    const METHOD: &'static str = "language/eventNotification";
}

pub(super) enum ServerStatus {}
impl lsp::notification::Notification for ServerStatus {
    type Params = Value;
    const METHOD: &'static str = "language/status";
}

enum ConfigurationUpdate {}
impl lsp::notification::Notification for ConfigurationUpdate {
    type Params = Value;
    const METHOD: &'static str = "java/projectConfigurationsUpdate";
}

enum Refresh {
    Read,
    BuildChanged {
        paths: BTreeSet<PathBuf>,
        full: bool,
    },
    Classpath(PathBuf),
    Started,
    Imported(BTreeSet<PathBuf>),
    Deleted(BTreeSet<PathBuf>),
}

/// Bound before the confirmation dialog. A newly opened project at the
/// same path cannot inherit approval from an earlier JDT session.
pub struct JavaModelReload {
    tree: WorktreeId,
    root: Arc<Path>,
    server: Weak<LanguageServer>,
    session: u64,
    generation: u64,
    trust: crate::trusted_worktrees::WorktreeTrustVersion,
}

struct Reimport {
    submitted: BTreeSet<PathBuf>,
    required: BTreeSet<PathBuf>,
}

impl Reimport {
    fn confirms(&self, change: &Refresh) -> bool {
        match change {
            Refresh::Classpath(path) => self.submitted.contains(path),
            Refresh::Imported(paths) => !self.submitted.is_disjoint(paths),
            _ => false,
        }
    }
}

fn changed_project() -> &'static str {
    i18n::t("Java project changed. Review it before reloading.")
}

pub(super) fn unconfirmed() -> &'static str {
    i18n::t("JDT did not confirm a new Java model. Check the build tools and dependencies.")
}

impl JavaModelReload {
    fn current(&self, project: &Project, cx: &App) -> bool {
        project.is_local()
            && !project.is_shared()
            && project.worktree_for_id(self.tree, cx).is_some_and(|tree| {
                let tree = tree.read(cx);
                tree.is_local()
                    && tree.is_visible()
                    && !tree.is_single_file()
                    && tree.abs_path() == self.root
            })
            && TrustedWorktrees::try_get_global(cx).and_then(|trusted| {
                trusted
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store, self.tree, cx)
            }) == Some(self.trust)
            && project.java_project(self.tree).is_some_and(|state| {
                state.session == self.session && state.server.ptr_eq(&self.server)
            })
            && self.server.upgrade().is_some_and(|server| {
                project
                    .lsp_store
                    .read(cx)
                    .language_server_for_id(server.server_id())
                    .is_some_and(|live| Arc::ptr_eq(&live, &server))
            })
    }

    fn submit(
        &self,
        project: &mut Project,
        server: &LanguageServer,
        directories: BTreeSet<PathBuf>,
        cx: &mut Context<Project>,
    ) -> anyhow::Result<Arc<Reimport>> {
        let stale = changed_project();
        ensure!(self.current(project, cx), "{stale}");
        let state = project.java_project(self.tree).context(stale)?;
        ensure!(
            state.generation == self.generation && state.reimport.strong_count() == 0,
            "{stale}"
        );
        let access = super::generated::Access::new(project, self.tree, cx).context(stale)?;
        let mut submitted = BTreeSet::new();
        let mut identifiers = Vec::new();
        let mut required = BTreeSet::new();
        for directory in directories {
            let mut manifest = None;
            for name in GRADLE_MANIFESTS
                .into_iter()
                .chain(["pom.xml", ".classpath"])
            {
                let file = directory.join(name);
                let Some(location) = project.find_project_path(&file, cx) else {
                    continue;
                };
                if location.worktree_id != self.tree
                    || !access.allows(&file)
                    || !project.entry_for_path(&location, cx).is_some_and(|entry| {
                        entry.is_file()
                            && !entry.is_private
                            && !entry.is_hidden
                            && !entry.is_ignored
                            && !entry.is_external
                            && !entry.is_fifo
                            && entry.canonical_path.is_none()
                    })
                {
                    continue;
                }
                ensure!(
                    !project
                        .get_open_buffer(&location, cx)
                        .is_some_and(|buffer| {
                            let buffer = buffer.read(cx);
                            buffer.is_dirty() || buffer.has_conflict()
                        }),
                    "{}",
                    i18n::t("Save changes to the build files before reloading.")
                );
                manifest.get_or_insert(file);
            }
            let Some(file) = manifest else { continue };
            if ["src/main/java", "src/test/java"].iter().any(|source| {
                let path = directory.join(source);
                let Some(location) = project.find_project_path(&path, cx) else {
                    return false;
                };
                location.worktree_id == self.tree
                    && access.allows(&path)
                    && project.entry_for_path(&location, cx).is_some_and(|entry| {
                        entry.is_dir() && !entry.is_ignored && !entry.is_hidden && !entry.is_private
                    })
            }) {
                required.insert(directory.clone());
            }
            submitted.insert(directory);
            let uri = lsp::Uri::from_file_path(file).ok().context(stale)?;
            identifiers.push(lsp::TextDocumentIdentifier { uri });
        }
        ensure!(
            !identifiers.is_empty(),
            "{}",
            i18n::t("No imported Java build files were found for this project.")
        );
        server
            .notify::<ConfigurationUpdate>(serde_json::json!({"identifiers": identifiers}))
            .map_err(|_| anyhow::anyhow!("{stale}"))?;
        let request = Arc::new(Reimport {
            submitted,
            required,
        });
        let id = server.server_id();
        let state = project.java_projects.servers.get_mut(&id).context(stale)?;
        state.reimport = Arc::downgrade(&request);
        state.confirmed_reload = false;
        project.schedule_java_import(id, Refresh::Read, cx);
        Ok(request)
    }
}

impl Project {
    fn processing_models(&self, tree: WorktreeId, cx: &App) -> Vec<Arc<crate::maven::MavenModel>> {
        self.maven
            .as_ref()
            .map(|store| store.read(cx).processing_models(tree))
            .unwrap_or_default()
    }

    pub(crate) fn suspend_generated_java(&mut self, cx: &mut Context<Self>) {
        self.lsp_store
            .update(cx, |store, _| store.invalidate_java_commit_reports(None));
        for state in self.java_projects.servers.values_mut() {
            state.generated_watch = None;
            state.generated_revision += 1;
            let Some(model) = state.snapshot.as_ref() else {
                continue;
            };
            for module in model
                .modules()
                .filter(|module| module.kind == JavaProjectKind::Maven)
            {
                let roots = module
                    .roots
                    .iter()
                    .filter(|r| {
                        r.generated == Some(super::JavaOrigin::Build)
                            && model.valid_generated_root(module, r)
                    })
                    .map(|r| r.path.clone())
                    .collect::<BTreeSet<_>>();
                if !roots.is_empty() {
                    state.held_roots.insert(module.directory.clone(), roots);
                }
            }
        }
    }

    pub(crate) fn java_processing_changed(&mut self, tree: WorktreeId, cx: &mut Context<Self>) {
        self.invalidate_java_commit_reports(tree, cx);
        let models = self.processing_models(tree, cx);
        let mut changed = false;
        for state in self
            .java_projects
            .servers
            .values_mut()
            .filter(|s| s.tree == tree && s.status() == &JavaImportStatus::Ready)
        {
            state.generated_revision += 1;
            for module in models.iter().flat_map(|m| &m.modules) {
                if let Some(directory) = module.directory() {
                    changed |= state.held_roots.remove(directory).is_some();
                }
            }
            let Some(imported) = state.imported.as_ref() else {
                continue;
            };
            let mut updated = match imported.with_maven_processing(&models) {
                Ok(model) => model,
                Err(error) => {
                    state.status = JavaImportStatus::Failed(error.to_string());
                    continue;
                }
            };
            if state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.processing == updated.processing)
            {
                continue;
            }
            state.generation += 1;
            updated.revision = state.generation;
            state.snapshot = Some(Arc::new(updated));
            changed = true;
        }
        if changed {
            self.sync_generated_java(cx);
            self.sync_spring_projects(cx);
        }
        cx.notify();
    }

    pub(crate) fn generated_java_directories(&self) -> impl Iterator<Item = &Path> {
        self.java_projects
            .protected
            .values()
            .flatten()
            .map(PathBuf::as_path)
    }

    pub fn is_generated_java(&self, path: &Path) -> bool {
        path.extension()
            .is_some_and(|extension| extension == "java")
            && self
                .java_projects
                .protected
                .values()
                .any(|roots| path.ancestors().any(|ancestor| roots.contains(ancestor)))
    }

    pub(crate) fn sync_generated_java(&mut self, cx: &mut Context<Self>) {
        let mut next = BTreeMap::<WorktreeId, BTreeSet<PathBuf>>::new();
        let mut watches = Vec::new();
        for (id, state) in &self.java_projects.servers {
            let Some(model) = state.snapshot() else {
                continue;
            };
            let mut roots = model.generated_roots();
            for (module, held) in &state.held_roots {
                for path in held {
                    let [owner] = model.owners(path) else {
                        continue;
                    };
                    let was_conventional = owner.kind
                        == super::JavaPathKind::Root(super::JavaRootKind::Source)
                        && model.module(module).is_some_and(|m| {
                            m.roots
                                .iter()
                                .filter(|r| r.path == *path)
                                .all(|r| r.generated == Some(super::JavaOrigin::Convention))
                        });
                    if &owner.module == module
                        && (was_conventional || owner.kind == super::JavaPathKind::Content)
                        && !model
                            .paths
                            .range(path.clone()..)
                            .take_while(|(other, _)| other.starts_with(path))
                            .any(|(other, _)| other != path)
                    {
                        roots.insert(path.clone());
                    }
                }
            }
            if !roots.is_empty() {
                next.entry(state.tree)
                    .or_default()
                    .extend(roots.iter().cloned());
            }
            if state.generated_watch.is_none()
                || self.java_projects.protected.get(&state.tree) != Some(&roots)
            {
                watches.push((
                    *id,
                    state.tree,
                    roots,
                    state.generated_cache.clone(),
                    state.generated_retry.clone(),
                ));
            }
        }
        for (id, tree, roots, cache, retry) in watches {
            let empty = roots.is_empty();
            let watch = super::generated::watch(self, tree, id, roots, cache, retry, cx);
            if let Some(state) = self.java_projects.servers.get_mut(&id) {
                if empty {
                    state.generated_retry.clear();
                }
                state.generated_watch = watch;
            }
        }
        if next == self.java_projects.protected {
            return;
        }
        let previous = std::mem::replace(&mut self.java_projects.protected, next);
        let mut trees = previous
            .keys()
            .chain(self.java_projects.protected.keys())
            .copied()
            .collect::<BTreeSet<_>>();
        trees.retain(|tree| previous.get(tree) != self.java_projects.protected.get(tree));
        self.lsp_store.update(cx, |store, cx| {
            for tree in trees {
                store.set_generated_java_roots(
                    tree,
                    self.java_projects
                        .protected
                        .get(&tree)
                        .cloned()
                        .unwrap_or_default(),
                    cx,
                );
            }
        });
    }

    pub(super) fn publish_generated_delta(
        &mut self,
        tree: WorktreeId,
        server: LanguageServerId,
        cache: super::generated::Cache,
        delta: Vec<lsp::FileEvent>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.is_shared() || !self.is_local() {
            return false;
        }
        let Ok(jdt) = self
            .lsp_store
            .update(cx, |store, cx| store.trusted_jdt(server, tree, cx))
        else {
            return false;
        };
        let Some(state) = self.java_projects.servers.get_mut(&server) else {
            return false;
        };
        if state.tree != tree || !state.server.ptr_eq(&Arc::downgrade(&jdt)) {
            return false;
        }
        let previous = state.generated_revision;
        let recovering = !state.generated_retry.is_empty();
        let result = state.deliver_generated(cache, &delta, |params| {
            jdt.notify::<lsp::notification::DidChangeWatchedFiles>(params)
        });
        if previous != state.generated_revision {
            self.lsp_store.update(cx, |store, _| {
                store.invalidate_java_commit_reports(Some(server))
            });
            cx.notify();
        }
        if let Err(error) = result {
            log::warn!("Could not refresh JDT generated sources: {error}");
            self.sync_spring_projects(cx);
            return false;
        }
        if recovering {
            self.sync_spring_projects(cx);
        }
        true
    }

    pub(crate) fn spring_imports(
        &self,
    ) -> Vec<(
        WorktreeId,
        LanguageServerId,
        JavaImportStatus,
        Option<Arc<JavaProjectSnapshot>>,
    )> {
        self.java_projects
            .servers
            .iter()
            .map(|(id, state)| {
                (
                    state.tree,
                    *id,
                    state.status().clone(),
                    state.snapshot.clone(),
                )
            })
            .collect()
    }

    /// In-memory and disk edits advance independently of the JDT import.
    pub fn java_source_revision(&self, tree: WorktreeId) -> u64 {
        self.java_projects.source_revision(tree)
    }

    fn invalidate_java_commit_reports(&self, tree: WorktreeId, cx: &mut Context<Self>) {
        let ids = self
            .java_projects_for_worktree(tree)
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        self.lsp_store.update(cx, |store, _| {
            for id in ids {
                store.invalidate_java_commit_reports(Some(id));
            }
        });
    }

    /// A document-bound navigation may select one JDT instance. Callers that
    /// apply changes or execute code require a unique import and pass None.
    pub fn java_semantic_state(
        &self,
        tree: WorktreeId,
        server: Option<LanguageServerId>,
    ) -> JavaSemanticState {
        if !self.is_local() || self.is_shared() {
            return JavaSemanticState::Restricted;
        }
        let mut imports = self.java_projects_for_worktree(tree);
        let Some((first, state)) = imports.next() else {
            return JavaSemanticState::Untracked;
        };
        match server {
            Some(id) if id != first => imports
                .find(|(candidate, _)| *candidate == id)
                .map_or(JavaSemanticState::Ambiguous, |(_, state)| {
                    state.semantic_state(id)
                }),
            None if imports.next().is_some() => JavaSemanticState::Ambiguous,
            _ => state.semantic_state(first),
        }
    }

    /// Returns the unambiguous import. Different JDT toolchains may share a worktree.
    pub fn java_project(&self, worktree: WorktreeId) -> Option<&JavaProjectState> {
        let mut states = self.java_projects_for_worktree(worktree);
        let (_, first) = states.next()?;
        states.next().is_none().then_some(first)
    }

    pub fn java_projects_for_worktree(
        &self,
        worktree: WorktreeId,
    ) -> impl Iterator<Item = (LanguageServerId, &JavaProjectState)> {
        self.java_projects
            .servers
            .iter()
            .filter(move |(_, state)| state.tree == worktree)
            .map(|(&id, state)| (id, state))
    }

    pub(crate) fn java_runtime_changed(
        &mut self,
        id: LanguageServerId,
        sdk: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.java_projects.servers.get_mut(&id)
            && state.default_sdk != sdk
        {
            state.default_sdk = sdk;
            self.schedule_java_import(id, Refresh::Read, cx);
        }
    }

    /// Project-wide UI hint, available before JDT starts. Never use it to authorize a build.
    pub fn has_java_project(&self, tree: &crate::Worktree) -> bool {
        self.java_projects
            .markers
            .get(&tree.id())
            .is_some_and(|paths| {
                paths.iter().any(|path| {
                    tree.entry_for_path(path).is_some_and(|entry| {
                        entry.is_file()
                            && !entry.is_external
                            && !entry.is_ignored
                            && !entry.is_private
                    })
                })
            })
    }

    /// Checks only ancestors in the existing Worktree index. Hints never establish module facts.
    pub fn java_project_hint(&self, path: &ProjectPath, cx: &App) -> Option<JavaProjectKind> {
        let tree = self.worktree_for_id(path.worktree_id, cx)?;
        let tree = tree.read(cx);
        for ancestor in path.path.ancestors() {
            let present = |name: &str| {
                RelPath::from_unix_str(name).ok().is_some_and(|file| {
                    tree.entry_for_path(&ancestor.join(file))
                        .is_some_and(|entry| {
                            entry.is_file() && !entry.is_external && !entry.is_ignored
                        })
                })
            };
            if present("pom.xml") {
                return Some(JavaProjectKind::Maven);
            }
            if GRADLE_MANIFESTS.into_iter().any(present) {
                return Some(JavaProjectKind::Gradle);
            }
            if present(".classpath") {
                return Some(JavaProjectKind::Eclipse);
            }
        }
        (path.path.extension() == Some("java")).then_some(JavaProjectKind::Plain)
    }

    /// Re-reads the server's imported state. Does not request execution of build scripts.
    pub fn refresh_java_project(&mut self, tree: WorktreeId, cx: &mut Context<Self>) {
        let ids: Vec<_> = self
            .java_projects_for_worktree(tree)
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            self.schedule_java_import(id, Refresh::Read, cx);
        }
    }

    pub fn prepare_java_reload(
        &self,
        tree: WorktreeId,
        cx: &App,
    ) -> anyhow::Result<JavaModelReload> {
        let stale = changed_project();
        let state = self.java_project(tree).context(stale)?;
        let trust = TrustedWorktrees::try_get_global(cx)
            .and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&self.worktree_store, tree, cx)
            })
            .context(stale)?;
        let reload = JavaModelReload {
            tree,
            root: state.root.clone(),
            server: state.server.clone(),
            session: state.session,
            generation: state.generation,
            trust,
        };
        ensure!(
            reload.current(self, cx)
                && state.reimport.strong_count() == 0
                && !matches!(
                    state.status(),
                    JavaImportStatus::Loading | JavaImportStatus::Restricted
                ),
            "{stale}"
        );
        Ok(reload)
    }

    /// Explicit user action. Unlike refresh_java_project, JDT may evaluate the
    /// selected project's build configuration to obtain a new classpath.
    pub fn reload_java_model(
        &mut self,
        reload: JavaModelReload,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        cx.spawn(async move |project, cx| {
            let stale = changed_project();
            let server = reload.server.upgrade().context(stale)?;
            let id = server.server_id();
            let tree = reload.tree;
            project.update(cx, |project, cx| {
                ensure!(
                    reload.current(project, cx)
                        && project
                            .java_project(tree)
                            .is_some_and(|state| state.generation == reload.generation),
                    "{stale}"
                );
                let binding = project
                    .lsp_store
                    .update(cx, |store, cx| store.trusted_jdt(id, tree, cx))
                    .map_err(|_| anyhow::anyhow!("{stale}"))?;
                ensure!(Arc::ptr_eq(&server, &binding), "{stale}");
                anyhow::Ok(())
            })??;
            let directories = jdt::project_directories(&server, &reload.root, true)
                .await
                .map_err(|_| anyhow::anyhow!("{}", unconfirmed()))?;
            let request = project.update(cx, |project, cx| {
                reload.submit(project, &server, directories, cx)
            })??;
            // M2E may add Java natures without emitting any classpath event.
            // Recheck the actual model with backoff, never resubmit the build.
            use futures::FutureExt as _;
            let mut delays =
                [400, 600, 1000, 1500, 2000, 3000, 4000, 6000, 8000, 11000].into_iter();
            let mut delay = delays.next().context(unconfirmed())?;
            let timeout = cx.background_executor().timer(jdt::IMPORT_TIMEOUT).fuse();
            futures::pin_mut!(timeout);
            loop {
                let expired = futures::select_biased! {
                    _ = timeout => true,
                    _ = cx.background_executor().timer(Duration::from_millis(delay)).fuse() => false,
                };
                let ready = project.update(cx, |project, cx| {
                    ensure!(reload.current(project, cx), "{stale}");
                    let state = project.java_project(tree).context(stale)?;
                    ensure!(state.reimport.ptr_eq(&Arc::downgrade(&request)), "{stale}");
                    if state.generation > reload.generation
                        && state.status() == &JavaImportStatus::Ready
                    {
                        return anyhow::Ok(true);
                    }
                    if expired {
                        // An explicit reload may span several classpath notifications.
                        // Its caller and every pending result share the same deadline.
                        let state = project.java_projects.servers.get_mut(&id).context(stale)?;
                        state.generation += 1;
                        state.task = None;
                        state.progress = None;
                        state.reimport = Weak::new();
                        state.status = JavaImportStatus::Failed(
                            "Java project reload timed out".into(),
                        );
                        cx.notify();
                        anyhow::bail!("{}", unconfirmed());
                    }
                    if state.progress.is_some() {
                        delay = 500;
                    } else {
                        delay = delays.next().context(unconfirmed())?;
                        if matches!(state.status(), JavaImportStatus::Failed(_)) {
                            project.schedule_java_import(id, Refresh::Read, cx);
                        }
                    }
                    Ok(false)
                })??;
                if ready {
                    return Ok(());
                }
            }
        })
    }

    pub(crate) fn observe_java_trust(cx: &mut Context<Self>) {
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                let (store, paths, restricted) = match event {
                    TrustedWorktreesEvent::Restricted(store, paths) => (store, paths, true),
                    TrustedWorktreesEvent::Trusted(store, paths) => (store, paths, false),
                };
                if *store != this.worktree_store.downgrade() {
                    return;
                }
                // A Gradle build can have no Java language server at all.
                if restricted {
                    if paths.is_empty() {
                        this.gradle.clear();
                    } else {
                        for path in paths {
                            if let PathTrust::Worktree(tree) = path {
                                this.gradle.remove(*tree);
                                if let Some(handle) = this.worktree_for_id(*tree, cx) {
                                    this.gradle.restrict_nested(&handle.read(cx).abs_path());
                                }
                            }
                        }
                    }
                }
                let mut resume = Vec::new();
                for (&id, state) in &mut this.java_projects.servers {
                    if !paths.contains(&PathTrust::Worktree(state.tree))
                        && !(restricted && paths.is_empty())
                    {
                        continue;
                    }
                    if restricted {
                        this.orm.remove(state.tree);
                        state.restrict();
                    } else if state.status == JavaImportStatus::Restricted {
                        state.status = JavaImportStatus::Loading;
                        resume.push(id);
                    }
                }
                for id in resume {
                    this.schedule_java_import(id, Refresh::Read, cx);
                }
                this.sync_generated_java(cx);
                this.sync_spring_projects(cx);
                cx.notify();
            })
            .detach();
        }
    }

    pub(crate) fn attach_java_project(
        &mut self,
        tree: WorktreeId,
        server: Arc<LanguageServer>,
        cx: &mut Context<Self>,
    ) {
        let id = server.server_id();
        if !self.is_local()
            || server.name() != JDTLS
            || self.java_projects.servers.contains_key(&id)
        {
            return;
        }
        let Some(worktree) = self.worktree_for_id(tree, cx) else {
            return;
        };
        let root = worktree.read(cx).abs_path();
        if !worktree.read(cx).is_local() || worktree.read(cx).is_single_file() {
            return;
        }
        let trusted = TrustedWorktrees::try_get_global(cx).is_none_or(|trusted| {
            trusted.update(cx, |trusted, cx| {
                trusted.can_trust(&self.worktree_store, tree, cx)
            })
        });
        let project = cx.weak_entity();
        self.lsp_store
            .update(cx, |store, _| store.bind_java_project(project.clone()));
        let status = server.on_notification::<ServerStatus, _>(move |params, cx| {
            if params.get("type").and_then(Value::as_str) == Some("Started")
                && let Some(project) = project.upgrade()
            {
                project.update(cx, |project, cx| {
                    project.schedule_java_import(id, Refresh::Started, cx);
                });
            }
        });
        let project = cx.weak_entity();
        let event = server.on_notification::<ProjectEvent, _>(move |params, cx| {
            if let Some(project) = project.upgrade() {
                project.update(cx, |project, cx| {
                    let Some(state) = project.java_projects.servers.get(&id) else {
                        return;
                    };
                    let affected = || {
                        params
                            .get("data")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .filter_map(|uri| jdt::local_path(uri, &state.root))
                            .collect()
                    };
                    let change = match params.get("eventType").and_then(Value::as_u64) {
                        Some(100) => {
                            let Some(path) = params
                                .get("data")
                                .and_then(Value::as_str)
                                .and_then(|uri| jdt::local_path(uri, &state.root))
                            else {
                                return;
                            };
                            Refresh::Classpath(path)
                        }
                        Some(kind @ (200 | 210)) => {
                            let paths: BTreeSet<_> = affected();
                            if paths.is_empty()
                                && params
                                    .get("data")
                                    .and_then(Value::as_array)
                                    .is_some_and(|items| !items.is_empty())
                            {
                                return;
                            }
                            if kind == 200 {
                                Refresh::Imported(paths)
                            } else {
                                Refresh::Deleted(paths)
                            }
                        }
                        _ => return,
                    };
                    project.schedule_java_import(id, change, cx);
                });
            }
        });
        self.java_projects.next_session += 1;
        self.java_projects.servers.insert(
            id,
            JavaProjectState {
                tree,
                session: self.java_projects.next_session,
                progress: None,
                status: if trusted {
                    JavaImportStatus::Loading
                } else {
                    JavaImportStatus::Restricted
                },
                snapshot: None,
                imported: None,
                jdt: None,
                gradle: None,
                generated_revision: 0,
                generated_watch: None,
                generated_cache: Default::default(),
                generated_retry: Default::default(),
                held_roots: Default::default(),
                root,
                server: Arc::downgrade(&server),
                _notifications: [status, event],
                task: None,
                generation: 0,
                pending: None,
                awaiting_sync: Default::default(),
                deleted: Default::default(),
                default_sdk: jdt::default_sdk(server.configuration()),
                reimport: Weak::new(),
                confirmed_reload: false,
            },
        );
        self.schedule_java_import(id, Refresh::Read, cx);
    }

    pub(crate) fn java_entries_changed(
        &mut self,
        tree: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let mut source_changes = changes.iter().filter(|(path, _, change)| {
            *change != PathChange::Loaded && JavaProjects::is_source_input(path)
        });
        if let Some((path, _, _)) = source_changes.next() {
            self.java_projects.source_changed(tree);
            if self.java_refactoring.is_busy() {
                self.java_refactoring.source_changed(tree, path);
                for (path, _, _) in source_changes {
                    self.java_refactoring.source_changed(tree, path);
                }
            }
        }
        // Keep menu opening independent of the number of files in a non-Java worktree.
        for (path, _, change) in changes.iter() {
            if is_project_marker(path) {
                let markers = self.java_projects.markers.entry(tree).or_default();
                if *change == PathChange::Removed {
                    markers.remove(path);
                } else {
                    markers.insert(path.clone());
                }
            }
        }
        let Some((_, state)) = self.java_projects_for_worktree(tree).next() else {
            return;
        };
        let mut changed = BTreeSet::new();
        let mut full = false;
        for (path, _, change) in changes.iter() {
            if *change == PathChange::Loaded {
                continue;
            }
            let Some(name) = path.file_name() else {
                continue;
            };
            // JDT also writes this metadata as a result of an import. Reading it
            // back must not require another approval to reload the build.
            if matches!(
                name,
                ".classpath" | ".project" | "org.eclipse.jdt.core.prefs" | "module-info.java"
            ) {
                full = true;
                continue;
            }
            if matches!(
                name,
                "pom.xml"
                    | "gradle.properties"
                    | "libs.versions.toml"
                    | "gradle-wrapper.properties"
                    | "maven.config"
                    | "toolchains.xml"
            ) || name.ends_with(".gradle")
                || name.ends_with(".gradle.kts")
            {
                let directory = path.parent().unwrap_or(RelPath::empty());
                let path = state.root.join(directory.as_std_path());
                let descriptor = matches!(name, "pom.xml" | "build.gradle" | "build.gradle.kts");
                let local =
                    descriptor && *change == PathChange::Updated && path != state.root.as_ref();
                full |= !local;
                changed.insert(if descriptor {
                    path
                } else {
                    state.root.to_path_buf()
                });
            }
        }
        if full || !changed.is_empty() {
            let ids: Vec<_> = self
                .java_projects_for_worktree(tree)
                .map(|(id, _)| id)
                .collect();
            for id in ids {
                self.schedule_java_import(
                    id,
                    Refresh::BuildChanged {
                        paths: changed.clone(),
                        full,
                    },
                    cx,
                );
            }
        }
    }

    fn schedule_java_import(
        &mut self,
        id: LanguageServerId,
        change: Refresh,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.java_projects.servers.get_mut(&id) else {
            return;
        };
        if state.status == JavaImportStatus::Restricted {
            return;
        }
        if let Some(request) = state.reimport.upgrade() {
            state.confirmed_reload |= request.confirms(&change);
        }
        if matches!(
            &change,
            Refresh::Imported(_) | Refresh::Deleted(_) | Refresh::Classpath(_)
        ) {
            self.lsp_store
                .update(cx, |store, _| store.invalidate_java_classes_for(id));
        }
        self.lsp_store.update(cx, |store, _| {
            store.invalidate_java_commit_reports(Some(id))
        });
        // A filesystem event invalidates the snapshot, but only JDT can confirm a reload.
        match change {
            Refresh::BuildChanged { paths, full } => {
                if !paths.is_empty() {
                    state.gradle = None;
                }
                if full
                    || state.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot
                            .parents
                            .values()
                            .any(|(parent, _)| paths.contains(parent))
                    })
                {
                    state.pending = None;
                }
                if let Some(pending) = &mut state.pending {
                    pending.extend(paths.iter().cloned());
                }
                state.awaiting_sync.extend(paths);
            }
            Refresh::Classpath(path) => {
                state.awaiting_sync.remove(&path);
                if state.awaiting_sync.contains(state.root.as_ref()) {
                    state.pending = None;
                }
                if let Some(pending) = &mut state.pending {
                    pending.insert(path);
                }
            }
            Refresh::Started => {
                state.pending = None;
                state.awaiting_sync.clear();
            }
            Refresh::Imported(paths) => {
                state.pending = None;
                for path in paths {
                    state.awaiting_sync.remove(&path);
                    state.deleted.remove(&path);
                }
            }
            Refresh::Deleted(paths) => {
                state.pending = None;
                state
                    .awaiting_sync
                    .retain(|path| !path.ancestors().any(|ancestor| paths.contains(ancestor)));
                // The server can remove a parent and then import just one
                // child again. Track the affected Java modules individually
                // so a later import can revoke exactly its own deletion.
                if let Some(snapshot) = &state.jdt {
                    for module in snapshot.modules() {
                        if module.kind != JavaProjectKind::Container
                            && module
                                .directory
                                .ancestors()
                                .any(|parent| paths.contains(parent))
                        {
                            state.deleted.insert(module.directory.clone());
                        }
                    }
                }
                state.deleted.extend(paths);
            }
            Refresh::Read => state.pending = None,
        }
        state.generation += 1;
        let generation = state.generation;
        let session = state.session;
        state.progress = Some(JavaImportProgress::Discovering);
        let status = if state.awaiting_sync.is_empty() {
            JavaImportStatus::Loading
        } else {
            JavaImportStatus::AwaitingBuildSync
        };
        if state.status != status {
            state.status = status;
            cx.notify();
        }
        state.task = Some(cx.spawn(async move |project, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            // Copy the final batch once, after the debounce window. Imports often report
            // one classpath notification per module in a single burst.
            let (progress, updates) = async_channel::unbounded();
            let Ok(Some(request)) = project.read_with(cx, |project, _| {
                let state = project.java_projects.servers.get(&id)?;
                if state.generation != generation || state.session != session {
                    return None;
                }
                Some((
                    jdt::Import {
                        progress: Some(progress),
                        server: state.server.upgrade()?,
                        root: state.root.clone(),
                        revision: generation,
                        previous: state.jdt.clone(),
                        changed: state.pending.clone(),
                        deleted: state.deleted.clone(),
                        default_sdk: state.default_sdk.clone(),
                    },
                    state.gradle.clone(),
                    state
                        .reimport
                        .upgrade()
                        .map(|request| (request, state.confirmed_reload)),
                ))
            }) else {
                return;
            };
            let (request, gradle, required) = request;
            let observer = project.clone();
            let _progress_task = cx.spawn(async move |cx| {
                while let Ok(phase) = updates.recv().await {
                    let Some(project) = observer.upgrade() else {
                        break;
                    };
                    project.update(cx, |project, cx| {
                        if let Some(state) = project.java_projects.servers.get_mut(&id)
                            && state.session == session
                            && state.generation == generation
                            && state.progress.is_some()
                        {
                            state.progress = Some(phase);
                            cx.notify();
                        }
                    });
                }
            });
            let result = cx
                .background_spawn(async move {
                    let jdt = Arc::new(match required {
                        Some((reload, confirmed)) => {
                            request.recover(&reload.required, confirmed).await?
                        }
                        None => request.run().await?,
                    });
                    let imported = match gradle {
                        Some(json) => Arc::new(jdt.with_gradle_source_sets(&json)?),
                        None => jdt.clone(),
                    };
                    anyhow::Ok((jdt, imported))
                })
                .await;
            if let Some(project) = project.upgrade() {
                project.update(cx, |project, cx| {
                    let Some(tree) = project
                        .java_projects
                        .servers
                        .get(&id)
                        .map(|state| state.tree)
                    else {
                        return;
                    };
                    let models = project.processing_models(tree, cx);
                    let Some(state) = project.java_projects.servers.get_mut(&id) else {
                        return;
                    };
                    if state.generation != generation || state.session != session {
                        return;
                    }
                    state.progress = None;
                    match result.and_then(|(jdt, imported)| {
                        let snapshot = if models.is_empty() {
                            imported.clone()
                        } else {
                            Arc::new(imported.with_maven_processing(&models)?)
                        };
                        anyhow::Ok((jdt, imported, snapshot))
                    }) {
                        Ok((jdt, imported, snapshot)) => {
                            // A deletion is authoritative even if the first classpath
                            // query failed. Consume it only when this model is visible.
                            state.deleted.clear();
                            state.jdt = Some(jdt);
                            state.imported = Some(imported);
                            state.snapshot = Some(snapshot);
                            state.pending = Some(BTreeSet::new());
                            state.status = if state.awaiting_sync.is_empty() {
                                JavaImportStatus::Ready
                            } else {
                                JavaImportStatus::AwaitingBuildSync
                            };
                        }
                        Err(error) => state.status = JavaImportStatus::Failed(error.to_string()),
                    }
                    // A publish received during import still describes the old classpath.
                    project.lsp_store.update(cx, |store, _| {
                        store.invalidate_java_commit_reports(Some(id))
                    });
                    project.sync_generated_java(cx);
                    project.sync_spring_projects(cx);
                    cx.notify();
                });
            }
        }));
        if !self.spring.slots.is_empty() {
            self.sync_spring_projects(cx);
        }
    }

    /// Publishes a build adapter's result only if the import it started with is still current.
    pub fn apply_java_gradle_source_sets(
        &mut self,
        tree: WorktreeId,
        base: Arc<JavaProjectSnapshot>,
        data: Vec<u8>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        cx.spawn(async move |project, cx| {
            let input = project
                .read_with(cx, |p, _| p.java_project(tree).and_then(|s| s.jdt.clone()))?
                .ok_or_else(|| anyhow::anyhow!("Missing Java import"))?;
            let data = Arc::<[u8]>::from(data);
            let json = data.clone();
            let updated = cx
                .background_spawn(async move { input.with_gradle_source_sets(&json) })
                .await?;
            project.update(cx, |project, cx| {
                project.publish_java_update(tree, &base, updated, data, cx)
            })?
        })
    }

    /// Resolves a JDT navigation target without probing the user's dependency cache.
    pub fn resolve_java_class(
        &mut self,
        tree: WorktreeId,
        module: PathBuf,
        class_uri: String,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<super::JavaLibrary>> {
        let mut candidates = self.java_projects_for_worktree(tree).filter(|(_, state)| {
            state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.module(&module).is_some())
        });
        let Some((id, generation, base, server)) = candidates.next().and_then(|(id, state)| {
            (state.status() == &JavaImportStatus::Ready).then_some((
                id,
                state.generation,
                state.snapshot.clone()?,
                state.server.upgrade()?,
            ))
        }) else {
            return Task::ready(Err(anyhow::anyhow!("Java project is not ready")));
        };
        if candidates.next().is_some() {
            return Task::ready(Err(anyhow::anyhow!(
                "Multiple JDT instances own this Java module"
            )));
        }
        cx.spawn(async move |project, cx| {
            let library = jdt::class_origin(&server, &base, &module, &class_uri).await?;
            drop(base);
            project.update(cx, |project, cx| {
                let snapshot = project
                    .java_projects
                    .servers
                    .get_mut(&id)
                    .filter(|state| {
                        state.tree == tree
                            && state.generation == generation
                            && state.status() == &JavaImportStatus::Ready
                    })
                    .and_then(|state| state.snapshot.as_mut())
                    .ok_or_else(|| anyhow::anyhow!("Java project changed during class lookup"))?;
                // An attachment enriches an existing import. Other class lookups for that
                // same import can still finish without invalidating each other.
                if JavaProjectSnapshot::cache_attachment(snapshot, &module, &library)? {
                    cx.notify();
                }
                Ok(library)
            })?
        })
    }

    fn publish_java_update(
        &mut self,
        tree: WorktreeId,
        base: &Arc<JavaProjectSnapshot>,
        mut updated: JavaProjectSnapshot,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let models = self.processing_models(tree, cx);
        let state = self
            .java_projects
            .servers
            .values_mut()
            .find(|state| {
                state.tree == tree
                    && state
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| Arc::ptr_eq(snapshot, base))
            })
            .ok_or_else(|| anyhow::anyhow!("Java project was closed"))?;
        anyhow::ensure!(
            state.status() == &JavaImportStatus::Ready,
            "Java project changed during the request"
        );
        state.generation += 1;
        updated.revision = state.generation;
        let updated = Arc::new(updated);
        state.snapshot = Some(if models.is_empty() {
            updated.clone()
        } else {
            Arc::new(updated.with_maven_processing(&models)?)
        });
        state.imported = Some(updated);
        state.gradle = Some(data);
        self.invalidate_java_commit_reports(tree, cx);
        self.sync_generated_java(cx);
        self.sync_spring_projects(cx);
        cx.notify();
        Ok(())
    }
}
