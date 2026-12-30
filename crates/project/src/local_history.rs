pub(crate) mod capture;
mod file_restore;
mod restore;
mod storage;
#[cfg(windows)]
mod windows;

use crate::{
    Event, File, PathChange, Project, ProjectPath, Worktree, WorktreeId, WorktreeSettings,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Task, WeakEntity};
use language::{Buffer, LocalFile as _};
use serde::{Deserialize, Serialize};
use settings::{Settings as _, SettingsStore};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use storage::{Record, Scope};
use util::rel_path::RelPath;

const RESTRICTED: &str = "Local history requires a trusted, local, unshared worktree";
const STALE: &str = "Local history changed. Open the preview again";
const CONFLICT: &str = "The file changed after this operation";
const BLOCKED: &str = "Local history does not allow this file";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Replace,
    Agent,
    Java,
    Save,
    Create,
    Rename,
    Delete,
    Restore,
}

impl HistorySource {
    pub fn is_file_operation(self) -> bool {
        matches!(
            self,
            Self::Save | Self::Create | Self::Rename | Self::Delete | Self::Restore
        )
    }

    pub fn is_saved(self) -> bool {
        self == Self::Java || self.is_file_operation()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HistoryChange {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub before: String,
    pub after: String,
}

impl crate::refactoring::disk::DiskChange for HistoryChange {
    fn file_edit(&self) -> crate::refactoring::disk::FileEdit<'_> {
        crate::refactoring::disk::FileEdit {
            old_path: self.old_path.as_deref(),
            new_path: self.new_path.as_deref(),
            before: &self.before,
            after: &self.after,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: String,
    pub source: HistorySource,
    /// Unix milliseconds, independent of the machine's current time zone.
    pub timestamp: u64,
    /// A worktree-relative label for this revision. Keep the record ID for all operations.
    pub primary_path: String,
    pub file_count: usize,
    pub saved: bool,
}

pub struct HistoryListing {
    pub entries: Vec<HistoryEntry>,
    pub unreadable: usize,
}

#[derive(Clone)]
pub struct HistoryOperation {
    pub tree: WorktreeId,
    pub entry: HistoryEntry,
    /// The current content is shown on the right even for conflicting files.
    /// The recorded digest, not this display text, authorizes a restore.
    pub changes: Vec<HistoryChange>,
    pub conflicts: Vec<usize>,
    session: Session,
    record: Record,
    checkout: crate::RefactoringRevision,
    versions: Rc<RefCell<Vec<Option<Version>>>>,
    selection: Rc<RefCell<Option<BTreeSet<usize>>>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Version {
    entity: EntityId,
    version: clock::Global,
}

struct Document {
    version: Version,
    snapshot: text::BufferSnapshot,
    dirty: bool,
}

#[derive(Default)]
struct Watches {
    epochs: HashMap<(EntityId, WorktreeId), Arc<AtomicU64>>,
    #[cfg(test)]
    data: Option<PathBuf>,
}

impl Global for Watches {}

#[derive(Clone)]
struct Session {
    tree: WorktreeId,
    owner: EntityId,
    trust: crate::trusted_worktrees::WorktreeTrustVersion,
    handle: WeakEntity<Worktree>,
    scope: Scope,
}

fn watch(tree: WorktreeId, cx: &mut Context<Project>) -> Arc<AtomicU64> {
    let key = (cx.entity_id(), tree);
    if let Some(epoch) = cx
        .try_global::<Watches>()
        .and_then(|state| state.epochs.get(&key))
    {
        return epoch.clone();
    }
    let generation = Arc::new(AtomicU64::new(0));
    cx.default_global::<Watches>()
        .epochs
        .insert(key, generation.clone());
    cx.on_release(move |_, cx| {
        if let Some(epoch) = cx.default_global::<Watches>().epochs.remove(&key) {
            epoch.fetch_add(1, Ordering::AcqRel);
        }
    })
    .detach();
    if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
        let generation = generation.clone();
        cx.subscribe(&trust, move |project, _, event, _| {
            if let TrustedWorktreesEvent::Restricted(owner, _) = event
                && *owner == project.worktree_store().downgrade()
            {
                generation.fetch_add(1, Ordering::AcqRel);
            }
        })
        .detach();
    }
    let policy_changed = {
        let generation = generation.clone();
        move |project: &mut Project, cx: &mut Context<Project>| {
            generation.fetch_add(1, Ordering::AcqRel);
            if project.worktree_for_id(tree, cx).is_some()
                && project.is_local()
                && !project.is_shared()
            {
                let refresh = project.local_history(tree, cx);
                cx.spawn(async move |_, _| {
                    if let Err(error) = refresh.await {
                        log::debug!("Could not revalidate local history: {error}");
                    }
                })
                .detach();
            }
        }
    };
    cx.observe_global::<SettingsStore>(policy_changed.clone())
        .detach();
    let changed = generation.clone();
    cx.subscribe_self(move |project, event, cx| match event {
        Event::Closed | Event::RemoteIdChanged(_) => {
            changed.fetch_add(1, Ordering::AcqRel);
        }
        Event::WorktreeRemoved(id) if *id == tree => {
            changed.fetch_add(1, Ordering::AcqRel);
        }
        Event::WorktreeAdded(_)
        | Event::WorktreeRemoved(_)
        | Event::WorktreePathsChanged { .. } => policy_changed(project, cx),
        Event::WorktreeUpdatedEntries(id, entries)
            if *id == tree
                && entries.iter().any(|(path, _, change)| {
                    *change != PathChange::Loaded
                        && matches!(path.file_name(), Some(".gitignore" | ".ignore"))
                }) =>
        {
            policy_changed(project, cx)
        }
        _ => {}
    })
    .detach();
    generation
}

impl Session {
    fn new(project: &Project, tree: WorktreeId, cx: &mut Context<Project>) -> Result<Self> {
        ensure!(!project.fs().is_fake(), RESTRICTED);
        let handle = project.worktree_for_id(tree, cx).context(RESTRICTED)?;
        let root = handle.read(cx).abs_path();
        let inode = handle.read(cx).root_entry().context(RESTRICTED)?.inode;
        let trust = TrustedWorktrees::try_get_global(cx)
            .and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
            })
            .context(RESTRICTED)?;
        let excluded = project
            .worktrees(cx)
            .map(|tree| tree.read(cx).abs_path())
            .collect();
        let generation = watch(tree, cx);
        #[cfg(not(test))]
        let data = paths::data_dir().clone();
        #[cfg(test)]
        let data = cx
            .global::<Watches>()
            .data
            .clone()
            .context("Tests require isolated history storage")?;
        let session = Self {
            tree,
            owner: project.worktree_store().entity_id(),
            trust,
            handle: handle.downgrade(),
            scope: Scope {
                root,
                inode,
                filesystem: project.fs().clone(),
                excluded,
                data,
                epoch: generation.load(Ordering::Acquire),
                generation,
            },
        };
        session.check(project, cx)?;
        Ok(session)
    }

    fn check(&self, project: &Project, cx: &mut App) -> Result<()> {
        ensure!(
            self.scope.current()
                && project.is_local()
                && !project.is_shared()
                && !project.is_read_only(cx),
            RESTRICTED
        );
        let handle = project.worktree_for_id(self.tree, cx).context(RESTRICTED)?;
        let worktree = handle.read(cx);
        ensure!(
            handle.downgrade() == self.handle
                && worktree.is_local()
                && worktree.is_visible()
                && !worktree.is_single_file()
                && worktree.abs_path() == self.scope.root
                && worktree
                    .root_entry()
                    .is_some_and(|entry| entry.inode == self.scope.inode),
            RESTRICTED
        );
        let owner = project.worktree_store();
        ensure!(owner.entity_id() == self.owner, RESTRICTED);
        let trust = TrustedWorktrees::try_get_global(cx).context(RESTRICTED)?;
        ensure!(
            trust.read(cx).worktree_trust_version(&owner, self.tree, cx) == Some(self.trust),
            RESTRICTED
        );
        Ok(())
    }

    fn path(&self, project: &Project, path: &Path, cx: &App) -> Result<ProjectPath> {
        let name = storage::relative(&self.scope.root, path)?;
        let relative = RelPath::from_unix_str(&name).ok().context(BLOCKED)?;
        let location = ProjectPath {
            worktree_id: self.tree,
            path: relative.into(),
        };
        let handle = self.handle.upgrade().context(STALE)?;
        let tree = handle.read(cx);
        ensure!(
            !project.is_generated_java(path)
                && tree
                    .as_local()
                    .is_some_and(|local| !local.is_file_ignored(relative))
                && !project.worktrees(cx).any(|other| {
                    let root = other.read(cx).abs_path();
                    other != handle && root.starts_with(&self.scope.root) && path.starts_with(root)
                }),
            BLOCKED
        );
        let allowed = |settings: &WorktreeSettings| {
            !settings.is_path_private(relative)
                && !settings.is_path_excluded(relative)
                && !settings.is_path_hidden(relative)
                && !settings.is_path_read_only(relative)
        };
        ensure!(
            allowed(WorktreeSettings::get_global(cx))
                && relative.ancestors().all(|part| {
                    let settings = WorktreeSettings::get(
                        Some(settings::SettingsLocation {
                            worktree_id: self.tree,
                            path: part,
                        }),
                        cx,
                    );
                    allowed(settings)
                        && tree.entry_for_path(part).is_none_or(|entry| {
                            !entry.is_private
                                && !entry.is_hidden
                                && !entry.is_external
                                && !entry.is_ignored
                                && entry.canonical_path.is_none()
                                && !entry.is_fifo
                        })
                }),
            BLOCKED
        );
        Ok(location)
    }

    fn record_allowed(&self, project: &Project, record: &Record, cx: &App) -> bool {
        record
            .paths()
            .all(|name| self.path(project, &self.scope.root.join(name), cx).is_ok())
    }

    fn document(&self, project: &Project, path: &Path, cx: &App) -> Result<Option<Document>> {
        let path = self.path(project, path, cx)?;
        let Some(handle) = project.get_open_buffer(&path, cx) else {
            return Ok(None);
        };
        let buffer = handle.read(cx);
        ensure!(
            !buffer.has_conflict()
                && buffer.len() <= storage::FILE_LIMIT
                && File::from_dyn(buffer.file()).is_some_and(|file| {
                    file.is_local
                        && !file.is_private
                        && file.worktree_id(cx) == self.tree
                        && file.path == path.path
                }),
            BLOCKED
        );
        Ok(Some(Document {
            version: Version {
                entity: handle.entity_id(),
                version: buffer.version(),
            },
            snapshot: buffer.text_snapshot(),
            dirty: buffer.is_dirty() || buffer.has_unsaved_edits(),
        }))
    }

    fn documents(
        &self,
        project: &Project,
        record: &Record,
        cx: &mut App,
    ) -> Result<Vec<Option<Document>>> {
        self.check(project, cx)?;
        ensure!(self.record_allowed(project, record, cx), BLOCKED);
        let mut size = 0;
        record
            .files
            .iter()
            .map(|file| {
                if file.old != file.new
                    && let Some(old) = &file.old
                {
                    ensure!(
                        self.document(project, &self.scope.root.join(old), cx)?
                            .is_none_or(|document| !document.dirty),
                        CONFLICT
                    );
                }
                // A deleted file can still have a live, editable tab. Remember
                // its revision even though there is no current disk occupant.
                let document = file
                    .new
                    .as_ref()
                    .or(file.old.as_ref())
                    .map(|path| self.document(project, &self.scope.root.join(path), cx))
                    .transpose()?
                    .flatten();
                if let Some(document) = &document {
                    size += document.snapshot.len();
                    ensure!(size <= storage::GROUP_LIMIT, BLOCKED);
                }
                Ok(document)
            })
            .collect()
    }
}

fn versions(documents: &[Option<Document>]) -> Vec<Option<Version>> {
    documents
        .iter()
        .map(|document| document.as_ref().map(|document| document.version.clone()))
        .collect()
}

fn texts(documents: Vec<Option<Document>>) -> Vec<Option<(String, bool)>> {
    documents
        .into_iter()
        .map(|document| document.map(|document| (document.snapshot.text(), document.dirty)))
        .collect()
}

impl Project {
    pub fn record_buffer_history(
        &mut self,
        source: HistorySource,
        changes: Vec<(Entity<Buffer>, text::BufferSnapshot)>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let capture = (|| {
            ensure!(
                !source.is_saved() && !changes.is_empty() && changes.len() <= storage::FILE_COUNT,
                BLOCKED
            );
            let first = changes.first().context(BLOCKED)?.0.read(cx);
            let tree = File::from_dyn(first.file())
                .context(BLOCKED)?
                .worktree_id(cx);
            let session = Session::new(self, tree, cx)?;
            let mut total = 0;
            let mut snapshots = Vec::new();
            let mut targets = Vec::new();
            for (buffer, before) in changes {
                let current = buffer.read(cx);
                let file = File::from_dyn(current.file()).context(BLOCKED)?;
                ensure!(
                    before.remote_id() == current.remote_id()
                        && file.worktree_id(cx) == tree
                        && before.len() <= storage::FILE_LIMIT
                        && current.len() <= storage::FILE_LIMIT,
                    BLOCKED
                );
                let path = file.abs_path(cx);
                let document = session.document(self, &path, cx)?.context(STALE)?;
                ensure!(document.version.entity == buffer.entity_id(), STALE);
                total += before.len().max(current.len());
                ensure!(total <= storage::GROUP_LIMIT, BLOCKED);
                snapshots.push((path, before, document.snapshot));
                targets.push((buffer, document.version.version));
            }
            anyhow::Ok((session, snapshots, targets))
        })();
        cx.spawn(async move |project, cx| {
            let (session, snapshots, targets) = capture?;
            let changes = cx
                .background_spawn(async move {
                    snapshots
                        .into_iter()
                        .filter_map(|(path, before, after)| {
                            let before = before.text();
                            let after = after.text();
                            (before != after).then(|| HistoryChange {
                                old_path: Some(path.clone()),
                                new_path: Some(path),
                                before,
                                after,
                            })
                        })
                        .collect()
                })
                .await;
            // BufferStore keeps weak handles. Closing a tab immediately after
            // an edit must not discard the postimage before publication.
            let result = project
                .update(cx, |project, cx| {
                    session.check(project, cx)?;
                    ensure!(
                        targets
                            .iter()
                            .all(|(buffer, version)| buffer.read(cx).version() == *version),
                        STALE
                    );
                    anyhow::Ok(project.record_local_history(session.tree, source, changes, cx))
                })??
                .await;
            drop(targets);
            result
        })
    }

    pub fn record_local_history(
        &self,
        tree: WorktreeId,
        source: HistorySource,
        changes: Vec<HistoryChange>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let capture = (|| {
            ensure!(!source.is_file_operation(), BLOCKED);
            let session = Session::new(self, tree, cx)?;
            ensure!(
                !changes.is_empty() && changes.len() <= storage::FILE_COUNT,
                BLOCKED
            );
            let mut paths = Vec::new();
            for change in &changes {
                for path in change.old_path.iter().chain(&change.new_path) {
                    session.path(self, path, cx)?;
                }
                let document = change
                    .new_path
                    .as_ref()
                    .map(|path| session.document(self, path, cx))
                    .transpose()?
                    .flatten();
                ensure!(source == HistorySource::Java || document.is_some(), STALE);
                paths.push(document);
            }
            anyhow::Ok((session, paths))
        })();
        cx.spawn(async move |project, cx| {
            let (session, documents) = capture?;
            let versions = versions(&documents);
            let scope = session.scope.clone();
            let (prepared, paths) = cx
                .background_spawn(async move {
                    let mut paths = Vec::new();
                    for (change, document) in changes.iter().zip(documents) {
                        if let Some(document) = document {
                            let after = if source == HistorySource::Java {
                                ensure!(!document.dirty, STALE);
                                change.after.replace("\r\n", "\n").replace('\r', "\n")
                            } else {
                                change.after.clone()
                            };
                            ensure!(document.snapshot.text() == after, STALE);
                        }
                        paths.push((change.old_path.clone(), change.new_path.clone()));
                    }
                    anyhow::Ok((scope.prepare(source, changes)?, paths))
                })
                .await?;
            project.update(cx, |project, cx| {
                session.check(project, cx)?;
                for ((old, new), version) in paths.iter().zip(versions) {
                    if let Some(old) = old {
                        session.path(project, old, cx)?;
                    }
                    if let Some(new) = new {
                        ensure!(
                            session.document(project, new, cx)?.map(|doc| doc.version) == version,
                            STALE
                        );
                    }
                }
                anyhow::Ok(())
            })??;
            let scope = session.scope.clone();
            let id = cx
                .background_spawn(async move { scope.publish(prepared) })
                .await?;
            project.update(cx, |project, cx| {
                session.check(project, cx)?;
                cx.emit(Event::LocalHistoryChanged(tree));
                anyhow::Ok(id)
            })?
        })
    }

    pub fn local_history(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<HistoryEntry>>> {
        let listing = self.local_history_listing(tree, cx);
        cx.spawn(async move |_, _| Ok(listing.await?.entries))
    }

    pub fn local_history_listing(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<HistoryListing>> {
        self.local_history_for(
            ProjectPath {
                worktree_id: tree,
                path: RelPath::empty_arc(),
            },
            cx,
        )
    }

    pub fn local_history_for(
        &self,
        scope: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Task<Result<HistoryListing>> {
        self.search_local_history(scope, String::new(), cx)
    }

    pub fn search_local_history(
        &self,
        scope: ProjectPath,
        query: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<HistoryListing>> {
        let ProjectPath {
            worktree_id: tree,
            path: filter,
        } = scope;
        let session = Session::new(self, tree, cx);
        cx.spawn(async move |project, cx| {
            let session = session?;
            let scope = session.scope.clone();
            let (records, unreadable) = cx.background_spawn(async move { scope.listing() }).await?;
            let (candidates, removed) = project.update(cx, |project, cx| {
                session.check(project, cx)?;
                let mut entries = Vec::new();
                let mut removed = Vec::new();
                for record in records {
                    if session.record_allowed(project, &record, cx) {
                        if filter.is_empty()
                            || record.paths().any(|name| {
                                RelPath::from_unix_str(name)
                                    .is_ok_and(|path| path.starts_with(&filter))
                            })
                        {
                            entries.push(record);
                        }
                    } else {
                        removed.push(record.entry.id);
                    }
                }
                anyhow::Ok((entries, removed))
            })??;
            if !removed.is_empty() {
                let scope = session.scope.clone();
                cx.background_spawn(async move { scope.remove(Some(removed)) })
                    .await?;
                project.update(cx, |project, cx| {
                    session.check(project, cx)?;
                    cx.emit(Event::LocalHistoryChanged(tree));
                    anyhow::Ok(())
                })??;
            }
            let (records, skipped) = if query.is_empty() || candidates.is_empty() {
                (candidates, 0)
            } else {
                let scope = session.scope.clone();
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let _cancel = util::defer({
                    let cancelled = cancelled.clone();
                    move || cancelled.store(true, Ordering::Release)
                });
                cx.background_spawn(
                    async move { scope.search(candidates, &filter, &query, &cancelled) },
                )
                .await?
            };
            project.update(cx, |project, cx| {
                session.check(project, cx)?;
                let entries = records
                    .into_iter()
                    .filter(|record| session.record_allowed(project, record, cx))
                    .map(|record| record.entry)
                    .collect();
                Ok(HistoryListing {
                    entries,
                    unreadable: unreadable + skipped,
                })
            })?
        })
    }

    pub fn read_local_history(
        &self,
        tree: WorktreeId,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<HistoryOperation>> {
        let session = Session::new(self, tree, cx).and_then(|session| {
            let checkout = self.refactoring_revision(tree, cx).context(RESTRICTED)?;
            Ok((session, checkout))
        });
        cx.spawn(async move |project, cx| {
            let (session, checkout) = session?;
            let scope = session.scope.clone();
            let record = cx
                .background_spawn(async move { scope.record(&id) })
                .await?;
            let documents =
                project.update(cx, |project, cx| session.documents(project, &record, cx))??;
            let observed = versions(&documents);
            let scope = session.scope.clone();
            let observed_record = record.clone();
            let (changes, conflicts) = cx
                .background_spawn(async move {
                    scope.preview_record(&observed_record, texts(documents))
                })
                .await?;
            project.update(cx, |project, cx| {
                ensure!(
                    checkout.is_current(project, cx)
                        && versions(&session.documents(project, &record, cx)?) == observed,
                    STALE
                );
                Ok(HistoryOperation {
                    tree,
                    entry: record.entry.clone(),
                    changes,
                    conflicts,
                    session,
                    record,
                    checkout,
                    versions: Rc::new(RefCell::new(observed)),
                    selection: Rc::default(),
                })
            })?
        })
    }

    /// Check the session and editor versions again in the foreground turn that
    /// applies the restore. The disk transaction still owns its final file checks.
    pub fn local_history_current(&self, operation: &HistoryOperation, cx: &mut App) -> bool {
        let session = &operation.session;
        if operation.tree != session.tree
            || operation.entry != operation.record.entry
            || operation.changes.len() != operation.record.files.len()
            || !operation.checkout.is_current(self, cx)
        {
            return false;
        }
        let Ok(documents) = session.documents(self, &operation.record, cx) else {
            return false;
        };
        let selected = operation.selection.borrow();
        let observed = operation.versions.borrow();
        documents
            .iter()
            .zip(observed.iter())
            .enumerate()
            .all(|(index, (current, old))| {
                if selected
                    .as_ref()
                    .is_some_and(|selected| !selected.contains(&index))
                {
                    return true;
                }
                match (old, current) {
                    (None, None) => true,
                    (Some(old), Some(current)) => *old == current.version,
                    (None, Some(current)) => !current.dirty,
                    _ => false,
                }
            })
    }

    pub fn check_local_history(
        &self,
        operation: &HistoryOperation,
        selected: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let operation = operation.clone();
        let capture = (|| {
            let unique: BTreeSet<_> = selected.iter().copied().collect();
            ensure!(
                !unique.is_empty()
                    && unique.len() == selected.len()
                    && unique.iter().all(|index| *index < operation.changes.len()
                        && !operation.conflicts.contains(index))
                    && (!operation.entry.saved || selected.len() == operation.changes.len()),
                CONFLICT
            );
            *operation.selection.borrow_mut() = Some(unique);
            ensure!(self.local_history_current(&operation, cx), STALE);
            operation.session.documents(self, &operation.record, cx)
        })();
        cx.spawn(async move |project, cx| {
            let documents = capture?;
            let observed = versions(&documents);
            let record = operation.record.clone();
            let scope = operation.session.scope.clone();
            operation
                .checkout
                .verify_checkout(scope.filesystem.as_ref())
                .await?;
            let (changes, conflicts) = cx
                .background_spawn(async move { scope.preview_record(&record, texts(documents)) })
                .await?;
            ensure!(
                selected.iter().all(|index| !conflicts.contains(index)
                    && changes.get(*index) == operation.changes.get(*index)),
                CONFLICT
            );
            project.update(cx, |project, cx| {
                ensure!(project.local_history_current(&operation, cx), STALE);
                let live = operation
                    .session
                    .documents(project, &operation.record, cx)?;
                let mut before = operation.versions.borrow_mut();
                for index in selected {
                    let actual = live
                        .get(index)
                        .context(STALE)?
                        .as_ref()
                        .map(|doc| doc.version.clone());
                    ensure!(observed.get(index) == Some(&actual), STALE);
                    *before.get_mut(index).context(STALE)? = actual;
                }
                Ok(())
            })?
        })
    }

    pub fn clear_local_history(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session = Session::new(self, tree, cx).map(|mut session| {
            session.scope.epoch = session.scope.generation.fetch_add(1, Ordering::AcqRel) + 1;
            session
        });
        cx.spawn(async move |project, cx| {
            let session = session?;
            let scope = session.scope.clone();
            cx.background_spawn(async move { scope.remove(None) })
                .await?;
            project.update(cx, |project, cx| {
                session.check(project, cx)?;
                cx.emit(Event::LocalHistoryChanged(tree));
                Ok(())
            })?
        })
    }
}

#[cfg(test)]
mod tests;
