use super::{Session, graph};
use crate::{Event, Project, ProjectPath, symbol_index};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, EntityId, Subscription};
use language::Buffer;
use std::{cell::RefCell, collections::BTreeMap, ops::Range, rc::Rc, sync::Arc};
use util::rel_path::RelPath;
use worktree::{Entry, PathChange, WorktreeId};

#[path = "cargo.rs"]
mod cargo;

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
                        || inputs.files.contains_key(&ProjectPath {
                            worktree_id: tree,
                            path: path.clone(),
                        }))
            };
            let invalid = match event {
                Event::WorktreeUpdatedEntries(id, changes) if tree == *id => changes
                    .iter()
                    .any(|(path, _, change)| *change != PathChange::Loaded && changed(path)),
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
    bytes: u64,
    attempted: usize,
}

pub(super) enum Permit {
    Local,
    Crates(Vec<String>),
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
            Self::Crates(names) => {
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                let reference = reference.clone();
                let names = names.clone();
                cx.background_spawn(
                    async move { graph::rust_call_import(&snapshot, reference, &names) },
                )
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
        for source in [caller, callee] {
            let file = RelPath::from_unix_str("Cargo.toml").ok()?;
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
        let caller = caller.path.as_unix_str().to_owned();
        let callee = callee.path.as_unix_str().to_owned();
        let manifests = self.cargo.clone();
        let aliases = cx
            .background_spawn(async move { cargo::imports(&manifests, &caller, &callee) })
            .await?;
        Some(if aliases.is_empty() {
            Permit::Local
        } else {
            Permit::Crates(aliases)
        })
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
                let value = toml::from_str::<toml::Value>(&text.to_string()).ok()?;
                Some(Some(Arc::new(value)))
            })
            .await?;
        if !cx.update(|cx| {
            session.access.current(session.project, cx)
                && stamp.current(session.project.read(cx), &path, cx)
        }) {
            return None;
        }
        if let Some(manifest) = parsed {
            self.cargo
                .insert(path.path.as_unix_str().to_owned(), manifest);
        }
        watch.0.borrow_mut().files.insert(path, stamp);
        Some(())
    }
}
