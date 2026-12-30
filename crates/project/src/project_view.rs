mod directory;
pub use directory::CheckedDirectories;
mod jvm;
mod packages;
mod write;
pub(crate) use write::read_only as entry_is_read_only;

use crate::{
    Entry, Project, ProjectEntryId, ProjectPath, WorktreeId, WorktreeSettings,
    symbol_index::{can_navigate, can_navigate_directory, directory_policies},
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use collections::{HashMap, HashSet};
use fs::Fs;
use gpui::{App, EntityId, SharedString, Task};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use util::{ResultExt as _, rel_path::RelPath};
use worktree::Snapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModuleKind {
    Java,
    Maven,
    Gradle,
    Cargo,
    Npm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    Code,
    Resource,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceRoot {
    pub directory: PathBuf,
    pub kind: SourceKind,
    pub test: bool,
    pub generated: bool,
    pub source_set: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Library {
    pub name: String,
    pub binary: Option<PathBuf>,
    pub sources: Option<PathBuf>,
    pub scope: Option<String>,
    pub test: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Module {
    pub directory: PathBuf,
    pub name: String,
    pub kind: ModuleKind,
    pub manifest: Option<PathBuf>,
    pub roots: Vec<SourceRoot>,
    pub libraries: Vec<Library>,
}

const MAX_MANIFEST: u64 = 512 * 1024;
const MANIFEST_BUDGET: u64 = 16 * 1024 * 1024;

type Boundaries = HashMap<ModuleKind, HashSet<Arc<RelPath>>>;

fn package_kind(path: &RelPath) -> Option<ModuleKind> {
    match path.file_name()? {
        "Cargo.toml" => Some(ModuleKind::Cargo),
        "package.json" | "pnpm-workspace.yaml" => Some(ModuleKind::Npm),
        _ => None,
    }
}

fn local_version(project: &Project, id: WorktreeId, cx: &App) -> Option<WorktreeTrustVersion> {
    if !project.is_local() || project.is_shared() || project.is_disconnected(cx) {
        return None;
    }
    let store = project.worktree_store();
    TrustedWorktrees::try_get_global(cx)?
        .read(cx)
        .worktree_trust_version(&store, id, cx)
}

fn nested_roots(project: &Project, tree: &Snapshot, cx: &App) -> Vec<Arc<RelPath>> {
    let mut roots = project
        .worktree_store()
        .read(cx)
        .worktrees()
        .filter_map(|handle| {
            let other = handle.read(cx);
            if other.id() == tree.id() {
                return None;
            }
            let absolute = other.abs_path();
            let relative = absolute.strip_prefix(tree.abs_path()).ok()?;
            RelPath::new(relative, tree.path_style())
                .ok()
                .map(|path| path.into_arc())
        })
        .collect::<Vec<_>>();
    roots.sort_unstable();
    roots
}

fn dirty_manifests(project: &Project, id: WorktreeId, cx: &App) -> HashSet<Arc<RelPath>> {
    project
        .opened_buffers(cx)
        .into_iter()
        .filter_map(|handle| {
            let buffer = handle.read(cx);
            let file = buffer.file()?;
            (file.worktree_id(cx) == id
                && package_kind(file.path()).is_some()
                && (buffer.is_dirty() || buffer.has_conflict()))
            .then(|| file.path().clone())
        })
        .collect()
}

// Match the directory budget used by Java context requests, including
// workspaces without Git metadata where scanning stops after five levels.
const PACKAGE_DIRECTORY_LIMIT: usize = 2048;

#[derive(Default)]
pub struct PackageScan {
    visited: HashSet<ProjectEntryId>,
}

/// The worktree, import and trust versions travel together. The view never
/// prompts for trust, runs a build or registers a manifest as an editor buffer.
pub struct ProjectViewInput {
    active: AtomicBool,
    entity: EntityId,
    entry_revision: u64,
    deferred_packages: OnceLock<Vec<Arc<RelPath>>>,
    trust: WorktreeTrustVersion,
    snapshot: Snapshot,
    fs: Arc<dyn Fs>,
    imports: jvm::Imports,
    nested: Vec<Arc<RelPath>>,
    policies: Vec<(Arc<RelPath>, WorktreeSettings)>,
    dirty: HashSet<Arc<RelPath>>,
}

impl ProjectViewInput {
    pub fn capture(project: &Project, id: WorktreeId, cx: &App) -> Option<Self> {
        let trust = local_version(project, id, cx)?;
        let handle = project.worktree_for_id(id, cx)?;
        let tree = handle.read(cx);
        if tree.is_single_file()
            || !can_navigate_directory(project, &ProjectPath::root_path(id), cx)
        {
            return None;
        }
        let snapshot = tree.snapshot();
        Some(Self {
            active: AtomicBool::new(true),
            entity: handle.entity_id(),
            entry_revision: tree.as_local()?.entry_revision(),
            deferred_packages: OnceLock::new(),
            trust,
            nested: nested_roots(project, &snapshot, cx),
            snapshot,
            fs: project.fs().clone(),
            imports: jvm::Imports::capture(project, id, cx),
            policies: directory_policies(id, cx),
            dirty: dirty_manifests(project, id, cx),
        })
    }

    pub fn is_current(&self, project: &Project, cx: &App) -> bool {
        let id = self.snapshot.id();
        let Some(handle) = project.worktree_for_id(id, cx) else {
            return false;
        };
        let tree = handle.read(cx);
        // The scanner can rebuild an identical index after an explicit
        // refresh and a watcher event for the same write. Such a publication
        // has no entry delta and does not wake the view a second time.
        tree.as_local()
            .is_some_and(|local| local.entry_revision() == self.entry_revision)
            && self.same_scope(project, &handle, cx)
    }

    fn same_scope(
        &self,
        project: &Project,
        handle: &gpui::Entity<worktree::Worktree>,
        cx: &App,
    ) -> bool {
        let id = self.snapshot.id();
        let tree = handle.read(cx);
        self.active.load(Ordering::Acquire)
            && handle.entity_id() == self.entity
            && tree.is_local()
            && tree.is_visible()
            && tree.abs_path() == *self.snapshot.abs_path()
            && local_version(project, id, cx) == Some(self.trust)
            && self.nested == nested_roots(project, &self.snapshot, cx)
            && self.dirty == dirty_manifests(project, id, cx)
            && self.policies == directory_policies(id, cx)
            && self.imports.is_current(project, id, cx)
            && can_navigate_directory(project, &ProjectPath::root_path(id), cx)
    }

    /// Reuse an already materialized tree after a content-only save. Both
    /// the entry identities and the inputs that define ownership must match.
    pub fn after_content_update(&self, project: &Project, cx: &App) -> Option<Self> {
        let id = self.snapshot.id();
        let handle = project.worktree_for_id(id, cx)?;
        let tree = handle.read(cx).as_local()?;
        let changes = tree.entry_updates_since(self.entry_revision)?;
        for (path, _, _) in changes.iter() {
            if package_kind(path).is_some()
                || matches!(
                    path.file_name(),
                    Some(
                        "pom.xml"
                            | "settings.gradle"
                            | "settings.gradle.kts"
                            | "build.gradle"
                            | "build.gradle.kts"
                    )
                )
            {
                return None;
            }
            let current = tree.entry_for_path(path)?;
            let mut previous = self.snapshot.entry_for_path(path)?.clone();
            previous.mtime = current.mtime;
            previous.size = current.size;
            if &previous != current {
                return None;
            }
        }
        if !self.same_scope(project, &handle, cx) {
            return None;
        }
        let mut next = Self::capture(project, id, cx)?;
        next.deferred_packages.clone_from(&self.deferred_packages);
        Some(next)
    }

    pub fn has_deferred_packages(&self) -> bool {
        self.deferred_packages
            .get()
            .is_some_and(|paths| !paths.is_empty())
    }

    /// Package rows have no physical directory to expand. Request only
    /// the next level of authorized source roots, once per directory.
    pub fn expand_package_sources(
        &self,
        project: &Project,
        scan: &mut PackageScan,
        cx: &App,
    ) -> Option<Task<()>> {
        use futures::StreamExt as _;
        let paths = self.deferred_packages.get()?;
        if paths.is_empty() || !self.is_current(project, cx) {
            return None;
        }
        let tree = project
            .worktree_for_id(self.snapshot.id(), cx)?
            .read(cx)
            .as_local()?;
        let directories = paths
            .iter()
            .filter_map(|path| {
                let entry = self.snapshot.entry_for_path(path)?;
                if !entry.kind.is_unloaded()
                    || scan.visited.len() >= PACKAGE_DIRECTORY_LIMIT
                    || !scan.visited.insert(entry.id)
                {
                    return None;
                }
                Some(path.clone())
            })
            .collect::<Vec<_>>();
        if directories.is_empty() {
            return None;
        }
        let mut refresh = tree.refresh_entries_for_paths(directories);
        Some(cx.background_executor().spawn(async move {
            refresh.next().await;
        }))
    }

    pub fn load(self: &Arc<Self>, project: &Project, cx: &App) -> Task<Option<ProjectView>> {
        if !self.is_current(project, cx) {
            return Task::ready(None);
        }
        let input = self.clone();
        cx.background_executor().spawn(async move {
            let result = input.build().await;
            input.active.load(Ordering::Acquire).then_some(result)
        })
    }

    pub fn retire(&self) {
        self.active.store(false, Ordering::Release);
    }

    pub fn current_entry<'a>(
        &self,
        path: &RelPath,
        project: &'a Project,
        cx: &'a App,
    ) -> Option<&'a Entry> {
        let previous = self.snapshot.entry_for_path(path)?;
        let target = ProjectPath {
            worktree_id: self.snapshot.id(),
            path: previous.path.clone(),
        };
        let current = project.entry_for_path(&target, cx)?;
        if previous.id != current.id
            || previous.inode != current.inode
            || previous.is_dir() != current.is_dir()
            || current.is_ignored
            || current.is_hidden
            || !self.is_current(project, cx)
        {
            return None;
        }
        let allowed = if current.is_dir() {
            can_navigate_directory(project, &target, cx)
        } else {
            can_navigate(project, &target, false, cx)
        };
        allowed.then_some(current)
    }

    fn relative(&self, path: &Path) -> Option<&Entry> {
        let relative = path.strip_prefix(self.snapshot.abs_path()).ok()?;
        let path = RelPath::new(relative, self.snapshot.path_style()).ok()?;
        self.entry(&path)
    }

    fn entry(&self, path: &RelPath) -> Option<&Entry> {
        let entry = self.snapshot.entry_for_path(path)?;
        if path.as_unix_str().chars().any(char::is_control)
            || self.nested.iter().any(|root| path.starts_with(root))
            || self.policies.iter().any(|(root, rules)| {
                path.starts_with(root)
                    && (rules.is_path_private(path)
                        || rules.is_path_excluded(path)
                        || rules.is_path_hidden(path))
            })
            || !path.ancestors().all(|parent| {
                self.snapshot.entry_for_path(parent).is_some_and(|entry| {
                    !entry.is_private
                        && !entry.is_external
                        && !entry.is_hidden
                        && !entry.is_ignored
                        && !entry.is_fifo
                        && entry.canonical_path.is_none()
                })
            })
        {
            return None;
        }
        Some(entry)
    }

    async fn read_manifest(&self, absolute: &Path, entry: &Entry) -> anyhow::Result<String> {
        let matches = |metadata: Option<fs::Metadata>| {
            metadata.is_some_and(|metadata| {
                !metadata.is_symlink
                    && !metadata.is_dir
                    && !metadata.is_fifo
                    && metadata.inode == entry.inode
                    && metadata.len == entry.size
                    && Some(metadata.mtime) == entry.mtime
            })
        };
        anyhow::ensure!(
            matches(self.fs.metadata(absolute).await?) && self.active.load(Ordering::Acquire),
            "Manifest changed"
        );
        let text = crate::java_project::source::read_document(absolute, &self.fs).await?;
        anyhow::ensure!(
            text.len() as u64 <= MAX_MANIFEST && matches(self.fs.metadata(absolute).await?),
            "Manifest changed during read"
        );
        Ok(text.to_string())
    }

    fn excluded_manifests(&self) -> Boundaries {
        let mut excluded = Boundaries::default();
        // Exclusions remove the manifest entry itself. Its absence is not
        // evidence that a nested package is an independent workspace.
        for name in ["Cargo.toml", "package.json", "pnpm-workspace.yaml"] {
            let Some(filename) = RelPath::from_unix_str(name).log_err() else {
                continue;
            };
            let Some(kind) = package_kind(filename) else {
                continue;
            };
            for folder in self
                .snapshot
                .entries(false, 0)
                .filter(|entry| entry.is_dir())
            {
                if !self.active.load(Ordering::Acquire) {
                    return excluded;
                }
                let path = folder.path.join(filename);
                if self.policies.iter().any(|(base, policy)| {
                    folder.path.starts_with(base)
                        && (policy.file_scan_exclusions.is_match(&path)
                            || policy.private_files.is_match(&path)
                            || policy.hidden_files.is_match(&path))
                }) {
                    excluded
                        .entry(kind)
                        .or_default()
                        .insert(folder.path.clone());
                }
            }
        }
        excluded
    }

    async fn build(&self) -> ProjectView {
        let root = self.snapshot.abs_path();
        let mut denied = self.excluded_manifests();
        let mut boundaries = denied.clone();
        let mut pending = Vec::new();
        let mut incomplete = false;
        for path in &self.dirty {
            if let (Some(parent), Some(kind)) = (path.parent(), package_kind(path)) {
                denied.entry(kind).or_default().insert(parent.into());
                boundaries.entry(kind).or_default().insert(parent.into());
            }
        }
        for entry in self.snapshot.files(true, 0) {
            if !self.active.load(Ordering::Acquire) {
                return ProjectView::default();
            }
            let (Some(kind), Some(parent)) = (package_kind(&entry.path), entry.path.parent())
            else {
                continue;
            };
            boundaries.entry(kind).or_default().insert(parent.into());
            let visible = self.entry(&entry.path).is_some();
            if !visible || entry.size > MAX_MANIFEST || self.dirty.contains(&entry.path) {
                incomplete |= visible;
                denied.entry(kind).or_default().insert(parent.into());
            } else {
                pending.push((entry, kind, parent));
            }
        }
        let mut remaining = MANIFEST_BUDGET;
        let mut manifests = BTreeMap::new();
        let blocked = |denied: &Boundaries, kind, path: &RelPath| {
            denied
                .get(&kind)
                .is_some_and(|roots| path.ancestors().any(|part| roots.contains(part)))
        };
        for (entry, kind, parent) in pending {
            if !self.active.load(Ordering::Acquire) {
                return ProjectView::default();
            }
            if blocked(&denied, kind, parent) {
                continue;
            }
            let absolute = root.join(entry.path.as_std_path());
            if entry.size <= remaining {
                remaining -= entry.size;
                if let Some(text) = self.read_manifest(&absolute, entry).await.log_err() {
                    manifests.insert(absolute, text);
                    continue;
                }
            }
            incomplete = true;
            denied.entry(kind).or_default().insert(parent.into());
        }
        // A failed ancestor read can come after an alphabetically earlier
        // child. Filter again before interpreting any workspace membership.
        manifests.retain(|file, _| {
            self.relative(file).is_some_and(|entry| {
                package_kind(&entry.path).is_some_and(|kind| !blocked(&denied, kind, &entry.path))
            })
        });
        let mut modules = self.imports.modules();
        modules.extend(packages::modules(root, &manifests));
        self.project(modules, incomplete, &boundaries)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Modules,
    Packages,
}

/// Keys live inside one worktree. A package can denote several directories,
/// and must never be converted to an arbitrary directory's entry id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Root,
    Module(ProjectEntryId, ModuleKind),
    Package(SharedString),
    Entry(ProjectEntryId),
    Libraries(ProjectEntryId, ModuleKind),
    Library(ProjectEntryId, ModuleKind, Arc<Library>),
    Conflict(ProjectEntryId),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub key: Key,
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub source: Option<Arc<SourceRoot>>,
    pub path: Option<Arc<RelPath>>,
    pub module: Option<Arc<RelPath>>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub directory: bool,
    pub unloaded: bool,
}

impl Node {
    fn group(key: Key, title: impl Into<SharedString>) -> Self {
        Self {
            key,
            title: title.into(),
            detail: None,
            source: None,
            path: None,
            module: None,
            parent: None,
            children: Vec::new(),
            directory: true,
            unloaded: false,
        }
    }

    fn order(&self) -> u8 {
        match self.key {
            Key::Libraries(..) => 4,
            Key::Conflict(..) => 3,
            Key::Entry(_) if !self.directory => 2,
            Key::Entry(_) if self.source.is_none() => 1,
            _ => 0,
        }
    }
}

#[derive(Default)]
pub struct Tree {
    nodes: Vec<Node>,
    positions: HashMap<Key, usize>,
}

impl Tree {
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter()
    }

    pub fn get(&self, index: usize) -> Option<&Node> {
        self.nodes.get(index)
    }

    pub fn position(&self, key: &Key) -> Option<usize> {
        self.positions.get(key).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.len() <= 1
    }

    fn insert(&mut self, parent: Option<usize>, mut node: Node) -> usize {
        if let Some(position) = self.position(&node.key) {
            return position;
        }
        let ordinal = self.nodes.len();
        if let Some(folder) = parent.and_then(|index| self.nodes.get_mut(index)) {
            folder.children.push(ordinal);
        }
        node.parent = parent;
        self.positions.insert(node.key.clone(), ordinal);
        self.nodes.push(node);
        ordinal
    }

    fn sort(&mut self) {
        for index in 0..self.nodes.len() {
            let mut children = std::mem::take(&mut self.nodes[index].children);
            children.sort_by(|&left, &right| {
                let left = &self.nodes[left];
                let right = &self.nodes[right];
                left.order()
                    .cmp(&right.order())
                    .then_with(|| left.title.cmp(&right.title))
                    .then_with(|| left.detail.cmp(&right.detail))
                    .then_with(|| left.path.cmp(&right.path))
            });
            self.nodes[index].children = children;
        }
    }
}

#[derive(Default)]
pub struct ProjectView {
    modules: Tree,
    packages: Tree,
    pub incomplete: bool,
}

impl ProjectView {
    pub fn tree(&self, view: View) -> &Tree {
        match view {
            View::Modules => &self.modules,
            View::Packages => &self.packages,
        }
    }
}

struct Owner<'a> {
    module: &'a Module,
    directory: &'a Entry,
    source: Option<Arc<SourceRoot>>,
    anchor: &'a Entry,
}

fn package_label(directory: &Path, source: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in directory.strip_prefix(source).ok()? {
        let part = component.to_str()?;
        if !crate::java_project::package_part(part) {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("."))
}

fn visible_label(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

impl ProjectViewInput {
    fn project(
        &self,
        mut modules: Vec<Module>,
        mut incomplete: bool,
        boundaries: &Boundaries,
    ) -> ProjectView {
        let mut result = ProjectView::default();
        let root = Node::group(Key::Root, self.snapshot.root_name_str().to_owned());
        let root_index = result.modules.insert(None, root.clone());
        let packages_root = result.packages.insert(None, root);
        modules.sort();
        modules.dedup();
        let mut jvm_boundaries = self.imports.fallback_boundaries();
        let as_paths = |paths: std::collections::BTreeSet<PathBuf>| {
            paths
                .into_iter()
                .filter_map(|path| {
                    let relative = path.strip_prefix(self.snapshot.abs_path()).ok()?;
                    RelPath::new(relative, self.snapshot.path_style())
                        .ok()
                        .map(|path| path.into_arc())
                })
                .collect::<HashSet<_>>()
        };
        let hidden_paths = as_paths(self.imports.excluded_paths());
        let mut duplicates = HashSet::default();
        let mut seen = HashSet::default();
        for module in &modules {
            let id = (module.directory.clone(), module.kind);
            if !seen.insert(id.clone()) {
                duplicates.insert(id);
            }
        }
        modules.retain(|module| {
            let duplicate = duplicates.contains(&(module.directory.clone(), module.kind));
            let visible = !duplicate
                && visible_label(&module.name)
                && self.relative(&module.directory).is_some_and(|entry| {
                    entry.is_dir()
                        && !entry
                            .path
                            .ancestors()
                            .any(|path| hidden_paths.contains(path))
                })
                && module
                    .manifest
                    .as_ref()
                    .is_none_or(|manifest| self.relative(manifest).is_some_and(Entry::is_file));
            if !visible {
                incomplete |= duplicate;
                jvm_boundaries.insert(module.directory.clone());
                jvm_boundaries.extend(module.roots.iter().map(|source| source.directory.clone()));
            }
            visible
        });
        let jvm_boundaries = as_paths(jvm_boundaries);
        let mut owners: HashMap<&RelPath, Option<Owner<'_>>> = HashMap::default();
        for module in &modules {
            let Some(directory) = self
                .relative(&module.directory)
                .filter(|entry| entry.is_dir())
            else {
                continue;
            };
            let id = directory.id;
            let mut node = Node::group(Key::Module(id, module.kind), module.name.clone());
            node.module = Some(directory.path.clone());
            node.detail = (!directory.path.is_empty())
                .then(|| directory.path.as_unix_str().to_owned().into());
            if matches!(module.kind, ModuleKind::Cargo | ModuleKind::Npm) {
                result.packages.insert(Some(packages_root), node.clone());
            }
            let index = result.modules.insert(Some(root_index), node);
            let mut library_group = None;
            for library in &module.libraries {
                if !visible_label(&library.name)
                    || library.binary.iter().chain(&library.sources).any(|path| {
                        path.starts_with(self.snapshot.abs_path()) && self.relative(path).is_none()
                    })
                {
                    continue;
                }
                let parent = *library_group.get_or_insert_with(|| {
                    let mut folder = Node::group(Key::Libraries(id, module.kind), "");
                    folder.module = Some(directory.path.clone());
                    result.modules.insert(Some(index), folder)
                });
                let mut child = Node::group(
                    Key::Library(id, module.kind, Arc::new(library.clone())),
                    library.name.clone(),
                );
                child.directory = false;
                child.module = Some(directory.path.clone());
                child.detail = library
                    .scope
                    .as_deref()
                    .filter(|scope| visible_label(scope))
                    .map(|scope| scope.to_owned().into());
                result.modules.insert(Some(parent), child);
            }

            owners
                .entry(&directory.path)
                .and_modify(|current| {
                    *current = None;
                })
                .or_insert_with(|| {
                    Some(Owner {
                        module,
                        directory,
                        anchor: directory,
                        source: None,
                    })
                });
        }

        for module in &modules {
            let Some(directory) = self.relative(&module.directory) else {
                continue;
            };
            for source in &module.roots {
                let Some(anchor) = self.relative(&source.directory) else {
                    continue;
                };
                let file = match module.kind {
                    ModuleKind::Cargo => !matches!(
                        source
                            .directory
                            .strip_prefix(&module.directory)
                            .ok()
                            .and_then(Path::to_str),
                        Some("src" | "tests" | "benches")
                    ),
                    ModuleKind::Npm => true,
                    _ => false,
                };
                if file != anchor.is_file() {
                    continue;
                }
                let owner = Owner {
                    module,
                    directory,
                    anchor,
                    source: Some(Arc::new(source.clone())),
                };
                match owners.entry(&anchor.path) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Some(owner));
                    }
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let compatible = entry.get().as_ref().is_some_and(|current| {
                            std::ptr::eq(current.module, module)
                                && current
                                    .source
                                    .as_deref()
                                    .is_none_or(|previous| previous == source)
                        });
                        entry.insert(compatible.then_some(owner));
                    }
                }
            }
        }

        let mut deferred = Vec::new();
        let mut confirmed_java = HashMap::default();
        for owner in owners.values().flatten() {
            if let Some(source) = &owner.source
                && source.kind == SourceKind::Unknown
                && self
                    .imports
                    .java_package_root(&owner.module.directory, source)
            {
                let mut java = source.as_ref().clone();
                java.kind = SourceKind::Code;
                confirmed_java.insert(owner.anchor.id, Arc::new(java));
            }
        }

        // Directory order in the worktree places each parent before its
        // children. Each physical file appears at most once in either tree.
        for entry in self.snapshot.entries(false, 0) {
            if !self.active.load(Ordering::Acquire) {
                return ProjectView::default();
            }
            if !hidden_paths.is_empty()
                && entry
                    .path
                    .ancestors()
                    .any(|path| hidden_paths.contains(path))
            {
                continue;
            }
            let Some((base, owner)) = entry
                .path
                .ancestors()
                .find_map(|path| owners.get_key_value(path))
            else {
                continue;
            };
            let Some(owner) = owner else {
                if entry.path.as_ref() == *base && self.entry(&entry.path).is_some() {
                    incomplete = true;
                    let mut conflict =
                        Node::group(Key::Conflict(entry.id), entry.path.as_unix_str().to_owned());
                    conflict.directory = false;
                    result.modules.insert(Some(root_index), conflict);
                }
                continue;
            };
            if !matches!(owner.module.kind, ModuleKind::Cargo | ModuleKind::Npm)
                && !jvm_boundaries.is_empty()
                && entry
                    .path
                    .ancestors()
                    .take_while(|path| *path != owner.anchor.path.as_ref())
                    .any(|path| jvm_boundaries.contains(path))
            {
                continue;
            }
            if entry
                .path
                .ancestors()
                .take_while(|path| *path != owner.directory.path.as_ref())
                .any(|parent| {
                    boundaries
                        .get(&owner.module.kind)
                        .is_some_and(|roots| roots.contains(parent))
                })
                || self.entry(&entry.path).is_none()
            {
                continue;
            }
            let classpath = confirmed_java.get(&owner.anchor.id);
            if entry.kind.is_unloaded()
                && !matches!(owner.module.kind, ModuleKind::Cargo | ModuleKind::Npm)
            {
                let discover = if let Some(source) = &owner.source {
                    source.kind == SourceKind::Code || classpath.is_some()
                } else {
                    // The depth cutoff can also be above the imported root.
                    // Expand only an ancestor which is itself visible here.
                    let absolute = self.snapshot.abs_path().join(entry.path.as_std_path());
                    owner.module.roots.iter().any(|root| {
                        root.directory.starts_with(&absolute)
                            && (root.kind == SourceKind::Code
                                || (root.kind == SourceKind::Unknown
                                    && self
                                        .imports
                                        .java_package_root(&owner.module.directory, root)))
                    })
                };
                if discover {
                    if deferred.len() < PACKAGE_DIRECTORY_LIMIT {
                        deferred.push(entry.path.clone());
                    } else {
                        incomplete = true;
                    }
                }
            }
            // The module row replaces its physical directory. The directory
            // may still need expanding when it sits at the scan cutoff.
            if entry.id == owner.directory.id {
                continue;
            }
            let Some(filename) = entry.path.file_name() else {
                continue;
            };
            let mut node = Node::group(Key::Entry(entry.id), filename.to_owned());
            node.directory = entry.is_dir();
            node.unloaded = entry.kind.is_unloaded();
            node.path = Some(entry.path.clone());
            node.module = Some(owner.directory.path.clone());
            if entry.id == owner.anchor.id {
                node.source = owner.source.clone();
            }
            let module_key = Key::Module(owner.directory.id, owner.module.kind);
            let parent = entry
                .path
                .parent()
                .and_then(|path| self.snapshot.entry_for_path(path))
                .filter(|entry| entry.id != owner.directory.id)
                .map(|parent| Key::Entry(parent.id));
            let parent_for = |tree: &Tree| {
                if (entry.is_file() || owner.anchor.id != entry.id)
                    && let Some(index) = parent.as_ref().and_then(|key| tree.position(key))
                {
                    return Some(index);
                }
                tree.position(&module_key)
            };
            if owner.anchor.id == entry.id && entry.is_dir() {
                node.title = entry
                    .path
                    .strip_prefix(&owner.directory.path)
                    .unwrap_or(&entry.path)
                    .as_unix_str()
                    .to_owned()
                    .into();
            }
            result
                .modules
                .insert(parent_for(&result.modules), node.clone());
            if matches!(owner.module.kind, ModuleKind::Cargo | ModuleKind::Npm) {
                result.packages.insert(parent_for(&result.packages), node);
                continue;
            }
            let Some(source) = &owner.source else {
                continue;
            };
            if source.kind != SourceKind::Code && classpath.is_none() {
                continue;
            }
            if !entry.is_file() || (classpath.is_some() && entry.path.extension() != Some("java")) {
                continue;
            }
            let Some(parent) = entry.path.parent() else {
                continue;
            };
            let absolute = self.snapshot.abs_path().join(parent.as_std_path());
            let Some(package) = package_label(&absolute, &source.directory) else {
                continue;
            };
            let label: SharedString = package.into();
            let package = result.packages.insert(
                Some(packages_root),
                Node::group(Key::Package(label.clone()), label),
            );
            if let Some(source) = classpath {
                // A real Java file under the imported, unambiguous source
                // root corroborates its purpose for display only.
                let key = Key::Entry(owner.anchor.id);
                if let Some(index) = result.modules.position(&key)
                    && let Some(anchor) = result.modules.nodes.get_mut(index)
                {
                    anchor.source = Some(source.clone());
                }
            }
            node.source = Some(classpath.unwrap_or(source).clone());
            node.detail = Some(
                format!(
                    "{} · {}",
                    owner.module.name,
                    owner.anchor.path.as_unix_str()
                )
                .into(),
            );
            result.packages.insert(Some(package), node);
        }
        self.deferred_packages.get_or_init(|| deferred);
        result.incomplete = incomplete;
        result.modules.sort();
        result.packages.sort();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trusted_worktrees::{self, PathTrust};
    use fs::FakeFs;
    use gpui::{BorrowAppContext as _, Entity, TestAppContext};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    async fn setup(
        files: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<Project>, WorktreeId, ProjectViewInput) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/example"), files).await;
        let project = Project::test(fs.clone(), [path!("/example").as_ref()], cx).await;
        let id = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .expect("one worktree")
                .read(cx)
                .id()
        });
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trusted, cx| {
                    trusted.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
                });
        });
        cx.run_until_parked();
        let source = project
            .read_with(cx, |project, cx| ProjectViewInput::capture(project, id, cx))
            .expect("trusted root");
        (fs, project, id, source)
    }

    #[gpui::test]
    async fn module_views_stop_at_excluded_and_unreadable_children(cx: &mut TestAppContext) {
        let (_, _, _, input) = setup(json!({
            "package.json": r#"{"name":"store","workspaces":["packages/*"]}"#,
            "private": {"package.json": r#"{"name":"private"}"#, "leak.ts": ""},
            "packages": {
                "broken": {"package.json":"{","missing.ts":""},
                "allowed": {"package.json":r#"{"name":"core","main":"src/index.ts"}"#, "src":{"index.ts":""}}
            }
        }),cx).await;
        let result = input.build().await;
        for tree in [&result.modules, &result.packages] {
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| matches!(node.title.as_str(), "leak.ts" | "missing.ts"))
            );
            let file = tree
                .nodes
                .iter()
                .find(|node| node.title == "index.ts")
                .expect("package entry");
            let directory = tree
                .get(file.parent.expect("file parent"))
                .expect("directory");
            assert_eq!(directory.title, "src");
        }
    }

    #[gpui::test]
    async fn java_project_views_keep_split_packages_and_ambiguous_roots_distinct(
        cx: &mut TestAppContext,
    ) {
        let (_, _, _, input) = setup(json!({
            "orders": {"main":{"org":{"demo":{"Item.java":""}}}, "tests":{"org":{"demo":{"Item.java":""}}}},
            "audit": {"generated":{"org":{"demo":{"Item.java":""}}}},
            "shared":{"org":{"demo":{"Ambiguous.java":""}}}
        }),cx).await;
        let path = input.snapshot.abs_path();
        let root = |name: &str, test, generated| SourceRoot {
            directory: path.join(name),
            kind: SourceKind::Code,
            test,
            generated,
            source_set: None,
        };
        let module = |directory: &str, roots| Module {
            directory: path.join(directory),
            name: "core".into(),
            kind: ModuleKind::Java,
            manifest: None,
            roots,
            libraries: vec![Library {
                name: "model.jar".into(),
                binary: Some(path.parent().expect("parent").join("model.jar")),
                sources: None,
                scope: None,
                test: false,
            }],
        };
        let model = input.project(
            vec![
                module(
                    "orders",
                    vec![
                        root("orders/main", false, false),
                        root("orders/tests", true, false),
                        root("shared", false, false),
                    ],
                ),
                module(
                    "audit",
                    vec![
                        root("audit/generated", false, true),
                        root("shared", false, false),
                    ],
                ),
            ],
            false,
            &Boundaries::default(),
        );
        assert!(model.incomplete);
        let package = model
            .packages
            .nodes
            .iter()
            .find(|node| node.title == "org.demo")
            .expect("logical Java package");
        assert!(package.path.is_none());
        assert_eq!(package.children.len(), 3);
        let files = package
            .children
            .iter()
            .map(|&index| model.packages.get(index).expect("file"))
            .collect::<Vec<_>>();
        assert!(files.iter().all(|file| file.title == "Item.java"));
        assert_eq!(
            files
                .iter()
                .filter_map(|node| node.path.as_ref())
                .collect::<HashSet<_>>()
                .len(),
            3
        );
        assert_eq!(
            files
                .iter()
                .filter(|node| node.source.as_ref().is_some_and(|root| root.test))
                .count(),
            1
        );
        assert_eq!(
            files
                .iter()
                .filter(|node| node.source.as_ref().is_some_and(|root| root.generated))
                .count(),
            1
        );
        assert_eq!(
            model
                .modules
                .nodes
                .iter()
                .filter(|node| node.title == "model.jar" && node.path.is_none())
                .count(),
            2
        );
        assert!(
            model
                .modules
                .nodes
                .iter()
                .any(|node| matches!(node.key, Key::Conflict(_)) && node.path.is_none())
        );
        assert!(
            model
                .modules
                .nodes
                .iter()
                .all(|node| node.title != "Ambiguous.java")
        );
    }

    #[gpui::test]
    async fn project_view_revoked_or_retired_input_cannot_read_or_publish_manifests(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, id, input) = setup(
            json!({"Cargo.toml":"[package]\nname='one'\nversion='1.0.0'"}),
            cx,
        )
        .await;
        let input = Arc::new(input);
        let toggle = |allow: bool, cx: &mut TestAppContext| {
            cx.update(|cx| {
                let store = project.read(cx).worktree_store();
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust store")
                    .update(cx, |trust, cx| {
                        let roots = [PathTrust::Worktree(id)].into_iter().collect();
                        if allow {
                            trust.trust(&store, roots, cx);
                        } else {
                            trust.restrict(store.downgrade(), roots, cx);
                        }
                    });
            });
            cx.run_until_parked();
        };
        toggle(false, cx);
        let reads = fs.metadata_call_count();
        assert!(
            project
                .read_with(cx, |project, cx| ProjectViewInput::capture(project, id, cx))
                .is_none()
        );
        assert!(
            project
                .read_with(cx, |project, cx| input.load(project, cx))
                .await
                .is_none()
        );
        assert_eq!(fs.metadata_call_count(), reads);
        toggle(true, cx);
        let fresh = project.read_with(cx, |project, cx| {
            assert!(!input.is_current(project, cx));
            Arc::new(ProjectViewInput::capture(project, id, cx).expect("new generation"))
        });
        let task = project.read_with(cx, |project, cx| fresh.load(project, cx));
        fresh.retire();
        assert!(task.await.is_none());
    }

    #[gpui::test]
    async fn project_view_cannot_reuse_a_snapshot_after_manifest_replacement(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, id, input) = setup(
            json!({
                "Cargo.toml":"[package]\nname='one'\nversion='1.0.0'",
                "src":{"lib.rs":"pub fn inventory() {}"}
            }),
            cx,
        )
        .await;
        let old = input.build().await;
        assert!(old.modules.nodes.iter().any(|node| node.title == "one"));
        let source = RelPath::from_unix_str("src/lib.rs").expect("source");
        project.read_with(cx, |project, cx| {
            assert!(input.current_entry(source, project, cx).is_some())
        });
        fs.insert_file(
            path!("/example/Cargo.toml"),
            b"[package]\nname='two'\nversion='1.0.0'".to_vec(),
        )
        .await;
        cx.run_until_parked();
        let new = project.read_with(cx, |project, cx| {
            assert!(
                !input.is_current(project, cx),
                "old workspace name still usable"
            );
            assert!(input.current_entry(source, project, cx).is_none());
            ProjectViewInput::capture(project, id, cx).expect("latest snapshot")
        });
        assert!(
            new.build()
                .await
                .modules
                .nodes
                .iter()
                .any(|node| node.title == "two")
        );
    }

    #[gpui::test]
    async fn project_view_ignored_parent_is_not_an_absent_workspace_manifest(
        cx: &mut TestAppContext,
    ) {
        let (_,_,_,input)=setup(json!({
            ".git":{}, ".gitignore":"/package.json\n",
            "package.json":r#"{"workspaces":["apps/*"]}"#,
            "private":{"package.json":r#"{"name":"nested"}"#,"src":{"index.ts":""}},
            "rust":{"Cargo.toml":"[package]\nname='unrelated'\nversion='0.1.0'","src":{"lib.rs":""}}
        }),cx).await;
        let model = input.build().await;
        assert!(
            !model
                .modules
                .nodes
                .iter()
                .any(|node| node.title == "nested")
        );
        assert!(
            model
                .modules
                .nodes
                .iter()
                .any(|node| node.title == "unrelated")
        );
    }

    #[gpui::test]
    async fn project_view_hidden_module_never_falls_back_to_outer_sources(cx: &mut TestAppContext) {
        let (_, _, _, input) = setup(
            json!({
                ".git":{}, ".gitignore":"child/pom.xml\n",
                "pom.xml":"parent", "child":{"pom.xml":"private","src":{"Order.java":""}},
                "Top.java":""
            }),
            cx,
        )
        .await;
        let base = input.snapshot.abs_path();
        let member = |path: &str, name: &str| Module {
            directory: base.join(path),
            name: name.into(),
            kind: ModuleKind::Maven,
            manifest: Some(base.join(path).join("pom.xml")),
            roots: vec![SourceRoot {
                directory: base.join(path),
                kind: SourceKind::Code,
                test: false,
                generated: false,
                source_set: None,
            }],
            libraries: vec![],
        };
        let model = input.project(
            vec![member("", "parent"), member("child", "child")],
            false,
            &Boundaries::default(),
        );
        for tree in [&model.modules, &model.packages] {
            assert!(tree.nodes.iter().any(|node| node.title == "Top.java"));
            assert!(!tree.nodes.iter().any(|node| node.title == "Order.java"));
        }
    }

    #[gpui::test]
    async fn project_view_excluded_workspace_is_still_an_ownership_boundary(
        cx: &mut TestAppContext,
    ) {
        let (_,project,id,_) = setup(json!({
            "package.json":r#"{"name":"outer"}"#,
            "sub":{"package.json":r#"{"workspaces":["apps/*"]}"#,
                "hidden":{"package.json":r#"{"name":"not-a-member"}"#,"lib.ts":""}, "other.ts":""}
        }),cx).await;
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"file_scan_exclusions":["sub/package.json"]}"#, cx)
                    .expect("policy");
            })
        });
        cx.run_until_parked();
        let input = project
            .read_with(cx, |project, cx| ProjectViewInput::capture(project, id, cx))
            .expect("input");
        assert!(
            input
                .snapshot
                .entry_for_path(RelPath::from_unix_str("sub/package.json").expect("manifest"))
                .is_none()
        );
        let model = input.build().await;
        assert!(model.modules.nodes.iter().any(|node| node.title == "outer"));
        assert!(
            !model
                .modules
                .nodes
                .iter()
                .any(|node| matches!(node.title.as_str(), "not-a-member" | "other.ts" | "lib.ts"))
        );
    }

    #[gpui::test]
    async fn project_view_directory_action_protects_unlisted_read_only_descendants(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, id, _) = setup(
            json!({"folder":{"keep.lock":"retained","readme.md":""}}),
            cx,
        )
        .await;
        cx.update(|cx|cx.update_global::<SettingsStore,_>(|store,cx|{
            store.set_user_settings(r#"{"file_scan_exclusions":["folder/keep.lock"],"read_only_files":["**/*.lock"]}"#,cx).expect("policy");
        }));
        cx.run_until_parked();
        let tree = project.read_with(cx, |project, cx| {
            project.worktree_for_id(id, cx).expect("tree")
        });
        let folder = tree.read_with(cx, |tree, _| {
            assert!(
                tree.entry_for_path(RelPath::from_unix_str("folder/keep.lock").expect("file"))
                    .is_none()
            );
            tree.entry_for_path(RelPath::from_unix_str("folder").expect("directory"))
                .expect("folder")
                .id
        });
        let deletion = project
            .update(cx, |project, cx| project.delete_entry(folder, cx))
            .expect("delete response")
            .await;
        assert!(
            deletion.is_err(),
            "delete should not remove a hidden read-only file"
        );
        assert_eq!(
            fs.load(path!("/example/folder/keep.lock").as_ref())
                .await
                .expect("file retained"),
            "retained"
        );
    }
}
