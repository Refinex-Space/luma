use super::{Session, graph};
use crate::{Event, Project, ProjectPath, symbol_index};
use futures::StreamExt as _;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, EntityId, Subscription};
use language::Buffer;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    rc::Rc,
    sync::Arc,
};
use util::{ResultExt as _, rel_path::RelPath};
use worktree::{Entry, PathChange, WorktreeId};

#[path = "cargo.rs"]
mod cargo;
#[path = "npm.rs"]
mod npm;

const MAX_PATHS: usize = 64;
const MAX_DEPTH: usize = 24;
const MAX_FILE: u64 = 512 * 1024;
const MAX_TOTAL: u64 = 2 * 1024 * 1024;

#[derive(PartialEq)]
struct Stamp {
    entry: Option<Entry>,
    opened: Option<(EntityId, clock::Global)>,
}

impl Stamp {
    fn current(&self, owner: &Project, path: &ProjectPath, cx: &App) -> bool {
        if owner.entry_for_path(path, cx) != self.entry.as_ref() {
            return false;
        }
        match (&self.opened, owner.get_open_buffer(path, cx)) {
            (None, None) => true,
            (Some((id, version)), Some(handle)) if *id == handle.entity_id() => {
                let buffer = handle.read(cx);
                !buffer.is_dirty() && !buffer.has_conflict() && &buffer.version() == version
            }
            _ => false,
        }
    }

    fn capture(owner: &Project, path: &ProjectPath, cx: &App) -> Option<Self> {
        let entry = owner.entry_for_path(path, cx);
        let opened = if let Some(handle) = owner.get_open_buffer(path, cx) {
            let buffer = handle.read(cx);
            if buffer.is_dirty() || buffer.has_conflict() || entry.is_none() {
                return None;
            }
            Some((handle.entity_id(), buffer.version()))
        } else {
            None
        };
        Some(Self {
            entry: entry.cloned(),
            opened,
        })
    }
}

#[derive(Default)]
struct Inputs {
    // A missing nearer manifest is part of the proof of package ownership.
    files: BTreeMap<ProjectPath, Stamp>,
    groups: BTreeSet<Arc<RelPath>>,
    sealed: bool,
}

#[derive(Default)]
pub(super) struct Watch(Rc<RefCell<Inputs>>);

impl Watch {
    pub(super) fn subscribe(
        &self,
        tree: WorktreeId,
        filename: &'static str,
        active: async_channel::Sender<()>,
        cx: &mut Context<Project>,
    ) -> Subscription {
        let watched = self.0.clone();
        cx.subscribe(&cx.entity(), move |project, _, event, cx| {
            let inputs = watched.borrow();
            let changed = |path: &Arc<RelPath>| {
                path.file_name() == Some(filename)
                    && (!inputs.sealed
                        || path
                            .parent()
                            .and_then(RelPath::parent)
                            .is_some_and(|dir| inputs.groups.contains(dir))
                        || inputs.files.contains_key(&ProjectPath {
                            worktree_id: tree,
                            path: path.clone(),
                        }))
            };
            let invalid = match event {
                Event::WorktreeUpdatedEntries(id, changes) if tree == *id => {
                    changes.iter().any(|(path, _, change)| {
                        *change != PathChange::Loaded
                            && (changed(path)
                                || (*change != PathChange::Updated
                                    && path
                                        .parent()
                                        .is_some_and(|parent| inputs.groups.contains(parent))))
                    })
                }
                Event::BufferEdited { buffer_id, .. } => project
                    .buffer_for_id(*buffer_id, cx)
                    .and_then(|handle| {
                        Some(ProjectPath::from_file(handle.read(cx).file()?.as_ref(), cx))
                    })
                    .is_some_and(|path| path.worktree_id == tree && changed(&path.path)),
                _ => false,
            };
            if invalid {
                active.close();
            }
        })
    }

    pub(super) fn seal(&self) {
        self.0.borrow_mut().sealed = true;
    }

    pub(super) fn current(&self, owner: &Project, cx: &App) -> bool {
        self.0
            .borrow()
            .files
            .iter()
            .all(|(path, expected)| expected.current(owner, path, cx))
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    cargo: BTreeMap<String, Arc<toml::Value>>,
    npm: BTreeMap<String, Arc<serde_json::Value>>,
    expanded: BTreeSet<Arc<RelPath>>,
    bytes: u64,
    attempted: usize,
}

enum Manifest {
    Cargo(Arc<toml::Value>),
    Npm(Arc<serde_json::Value>),
}

pub(super) enum Permit {
    Local,
    Crates(Vec<String>),
    Packages(Vec<String>),
}

impl Permit {
    pub(super) async fn accepts(
        &self,
        buffer: &Entity<Buffer>,
        reference: &Range<usize>,
        cx: &mut AsyncApp,
    ) -> bool {
        match self {
            Self::Local => true,
            Self::Crates(names) | Self::Packages(names) => {
                let rust = matches!(self, Self::Crates(_));
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                let reference = reference.clone();
                let names = names.clone();
                cx.background_spawn(async move {
                    if rust {
                        graph::rust_call_import(&snapshot, reference, &names)
                    } else {
                        graph::typescript_call_import(&snapshot, reference, &names)
                    }
                })
                .await
            }
        }
    }
}

impl Catalog {
    pub(super) async fn permit(
        &mut self,
        caller: &ProjectPath,
        callee: &ProjectPath,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<Permit> {
        let rust = caller.path.extension() == Some("rs");
        let file = RelPath::from_unix_str(if rust { "Cargo.toml" } else { "package.json" }).ok()?;
        for source in [caller, callee] {
            for (depth, directory) in source.path.ancestors().skip(1).enumerate() {
                if depth >= MAX_DEPTH {
                    return None;
                }
                let path = ProjectPath {
                    worktree_id: source.worktree_id,
                    path: directory.join(file).into(),
                };
                self.load(path, session, cx).await?;
            }
        }
        if !rust {
            self.npm_members(caller, callee, session, cx).await?;
        }
        let caller = caller.path.as_unix_str().to_owned();
        let callee = callee.path.as_unix_str().to_owned();
        let aliases = if rust {
            let manifests = self.cargo.clone();
            cx.background_spawn(async move { cargo::imports(&manifests, &caller, &callee) })
                .await?
        } else {
            let manifests = self.npm.clone();
            cx.background_spawn(async move { npm::imports(&manifests, &caller, &callee) })
                .await?
        };
        Some(if aliases.is_empty() {
            Permit::Local
        } else if rust {
            Permit::Crates(aliases)
        } else {
            Permit::Packages(aliases)
        })
    }

    async fn npm_members(
        &mut self,
        caller: &ProjectPath,
        callee: &ProjectPath,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<()> {
        let file = RelPath::from_unix_str("package.json").ok()?;
        let owner = |path: &ProjectPath| {
            path.path
                .ancestors()
                .skip(1)
                .map(|directory| directory.join(file))
                .find(|path| self.npm.contains_key(path.as_unix_str()))
        };
        if owner(caller) == owner(callee) {
            return Some(());
        }
        // A package name is only unambiguous after checking the other members
        // of its workspace. Never ask npm to expand globs or follow node_modules.
        let mut roots = Vec::new();
        for directory in caller.path.ancestors().skip(1) {
            let path = directory.join(file);
            if let Some(value) = self.npm.get(path.as_unix_str())
                && value.get("workspaces").is_some()
                && !self.expanded.contains(directory)
            {
                roots.push((Arc::<RelPath>::from(directory), value.clone()));
            }
        }
        for (root, value) in roots {
            let patterns = npm::patterns(value.get("workspaces")?)?;
            if patterns.len() > MAX_PATHS {
                return None;
            }
            for pattern in patterns {
                let prefix = pattern.strip_suffix("/*");
                let directory = root.join(RelPath::from_unix_str(prefix.unwrap_or(pattern)).ok()?);
                if directory.components().count() > MAX_DEPTH {
                    return None;
                }
                let snapshot = Self::directory(&directory, caller.worktree_id, session, cx).await?;
                let members = if prefix.is_some() {
                    Self::check_member_names(&snapshot, &directory, session, cx).await?;
                    session
                        .access
                        .manifests
                        .0
                        .borrow_mut()
                        .groups
                        .insert(directory.clone().into());
                    snapshot
                        .child_entries(&directory)
                        .filter(|entry| entry.kind.is_dir())
                        .take(MAX_PATHS + 1)
                        .map(|entry| entry.path.clone())
                        .collect::<Vec<_>>()
                } else {
                    vec![directory.into()]
                };
                if members.len() > MAX_PATHS {
                    return None;
                }
                for member in members {
                    Self::directory(&member, caller.worktree_id, session, cx).await?;
                    let path = ProjectPath {
                        worktree_id: caller.worktree_id,
                        path: member.join(file).into(),
                    };
                    self.load(path, session, cx).await?;
                }
            }
            self.expanded.insert(root);
        }
        Some(())
    }

    async fn check_member_names(
        snapshot: &worktree::Snapshot,
        directory: &RelPath,
        session: &Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<()> {
        // A scan exclusion or a metadata failure can omit a sibling entirely.
        // Compare names at the approved parent only. A mismatch cannot be
        // resolved safely by opening the missing child's package.json.
        const MAX_ENTRIES: usize = 512;
        let mut expected = snapshot
            .child_entries(directory)
            .take(MAX_ENTRIES + 1)
            .map(|entry| entry.path.file_name().map(str::to_owned))
            .collect::<Option<BTreeSet<_>>>()?;
        if expected.len() > MAX_ENTRIES {
            return None;
        }
        let fs = session.project.read_with(cx, |owner, _| owner.fs().clone());
        let absolute = snapshot.absolutize(directory);
        let active = session.access.guard.source.active.clone();
        cx.background_spawn(async move {
            if active.is_closed()
                || util::paths::SanitizedPath::new(&fs.canonicalize(&absolute).await.ok()?)
                    .as_path()
                    != absolute
            {
                return None;
            }
            let mut entries = fs.read_dir(&absolute).await.ok()?;
            while let Some(item) = entries.next().await {
                if active.is_closed() || !expected.remove(item.ok()?.file_name()?.to_str()?) {
                    return None;
                }
            }
            expected.is_empty().then_some(())
        })
        .await
    }

    async fn directory(
        directory: &RelPath,
        tree: WorktreeId,
        session: &Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<worktree::Snapshot> {
        let manifest = ProjectPath {
            worktree_id: tree,
            path: directory
                .join(RelPath::from_unix_str("package.json").ok()?)
                .into(),
        };
        let handle = session
            .project
            .read_with(cx, |owner, cx| owner.worktree_for_id(tree, cx))?;
        let mut previous = None;
        for _ in 0..MAX_DEPTH {
            if !cx.update(|cx| session.access.current(session.project, cx)) {
                return None;
            }
            let snapshot = handle.read_with(cx, |worktree, _| worktree.snapshot());
            if let Some(entry) = snapshot.entry_for_path(directory)
                && entry.kind == worktree::EntryKind::Dir
                && session.project.read_with(cx, |owner, cx| {
                    symbol_index::can_check_manifest(owner, &manifest, cx)
                })
            {
                return Some(snapshot);
            }
            let id = session.project.read_with(cx, |owner, cx| {
                symbol_index::pending_source_directory(owner, &manifest, cx)
            })?;
            if previous == Some(id) {
                return None;
            }
            previous = Some(id);
            handle
                .update(cx, |worktree, cx| worktree.expand_entry(id, cx))?
                .await
                .log_err()?;
        }
        None
    }

    async fn load(
        &mut self,
        path: ProjectPath,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<()> {
        let watch = &session.access.manifests;
        {
            let inputs = watch.0.borrow();
            if inputs.files.contains_key(&path) {
                return Some(());
            }
        }
        // Invalid manifests also consume the query budget.
        if self.attempted >= MAX_PATHS {
            return None;
        }
        self.attempted += 1;
        let (stamp, fs, absolute) = cx.update(|cx| {
            let owner = session.project.read(cx);
            if !session.access.current(session.project, cx)
                || !symbol_index::can_check_manifest(owner, &path, cx)
            {
                return None;
            }
            let stamp = Stamp::capture(owner, &path, cx)?;
            if let Some(entry) = &stamp.entry
                && (!symbol_index::can_inspect_source(owner, &path, false, cx)
                    || entry.size > MAX_FILE.min(MAX_TOTAL.saturating_sub(self.bytes)))
            {
                return None;
            }
            Some((stamp, owner.fs().clone(), owner.absolute_path(&path, cx)?))
        })?;
        let is_cargo = path.path.file_name() == Some("Cargo.toml");
        let expected = stamp.entry.clone();
        self.bytes += expected.as_ref().map_or(0, |entry| entry.size);
        let active = session.access.guard.source.active.clone();
        let parsed = cx
            .background_spawn(async move {
                if active.is_closed() {
                    return None;
                }
                let metadata = fs.metadata(&absolute).await.ok()?;
                // An excluded, unreadable or not-yet-scanned entry must never look
                // like a package with no manifest. Do not open configs as LSP buffers.
                let Some(entry) = expected else {
                    return metadata.is_none().then_some(None);
                };
                let matches = |metadata: fs::Metadata| {
                    !metadata.is_symlink
                        && !metadata.is_dir
                        && !metadata.is_fifo
                        && metadata.inode == entry.inode
                        && metadata.len == entry.size
                        && entry.mtime == Some(metadata.mtime)
                };
                if !matches(metadata?) || active.is_closed() {
                    return None;
                }
                let text = crate::java_project::source::read_document(&absolute, &fs)
                    .await
                    .ok()?;
                // An atomic save may replace the path while a valid handle to
                // the previous file is open and before the watcher catches up.
                if text.len() as u64 > MAX_FILE
                    || active.is_closed()
                    || !matches(fs.metadata(&absolute).await.ok()??)
                {
                    return None;
                }
                let text = text.to_string();
                Some(Some(if is_cargo {
                    Manifest::Cargo(Arc::new(toml::from_str(&text).ok()?))
                } else {
                    Manifest::Npm(Arc::new(serde_json::from_str(&text).ok()?))
                }))
            })
            .await?;
        if !cx.update(|cx| {
            session.access.current(session.project, cx)
                && stamp.current(session.project.read(cx), &path, cx)
        }) {
            return None;
        }
        match parsed {
            Some(Manifest::Cargo(manifest)) => {
                self.cargo
                    .insert(path.path.as_unix_str().to_owned(), manifest);
            }
            Some(Manifest::Npm(manifest)) => {
                self.npm
                    .insert(path.path.as_unix_str().to_owned(), manifest);
            }
            None => {}
        }
        watch.0.borrow_mut().files.insert(path, stamp);
        Some(())
    }
}
