mod cache;
mod documents;
mod inputs;
mod names;

pub use documents::DocumentSnapshot;
pub use inputs::AnalysisVersions;
use inputs::{AnalysisVersion, RootInputs};
use names::Segment;
pub use names::{IndexedSymbol, PostingStats, SymbolMatch, SymbolQuery, signature};

use crate::{
    Entry, Event, Project, ProjectEntryId, ProjectPath, WorktreeId,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use async_lock::Semaphore;
use collections::{HashMap, HashSet};
use fs::{Fs, MTime};
use futures::{StreamExt, stream};
use gpui::{App, AppContext, BackgroundExecutor, Context, Entity, Priority, SharedString, Task};
use language::{Language, LanguageId, LanguageRegistry, SymbolKind};
use parking_lot::Mutex;
use postage::stream::Stream as _;
use serde::{Deserialize, Serialize};
use std::{
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use util::rel_path::RelPath;

const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const FILES_PER_SEGMENT: usize = 96;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexProgress {
    pub building: bool,
    pub total: usize,
    pub parsed: usize,
    pub reused: usize,
    pub skipped: usize,
    pub declarations: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootIndexState {
    Scanning,
    Partial,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootProgress {
    pub worktree_id: WorktreeId,
    pub generation: u64,
    pub state: RootIndexState,
    pub progress: IndexProgress,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Revision {
    id: ProjectEntryId,
    inode: u64,
    mtime: Option<MTime>,
    size: u64,
    language: Option<LanguageId>,
    cacheable: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    name: SharedString,
    container: u32,
    kind: i32,
    range: Range<u32>,
    row: u32,
    #[serde(default, rename = "lines", skip_serializing_if = "ItemRows::is_single")]
    item_rows: ItemRows,
    column: u32,
    #[serde(default, skip_serializing_if = "Record::no_signature")]
    signature: u64,
}

// Most items start on the name's line. Store preceding rows in the high
// word so the common case serializes as just the number of following rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct ItemRows(u64);

impl ItemRows {
    // Both distances cannot be u32::MAX for the same name. An unfinished
    // item has a navigation target but no attachable body, even on one line.
    const MISSING: Self = Self(u64::MAX);

    fn new(first: u32, name: u32, last: u32) -> Option<Self> {
        let preceding = name.checked_sub(first)?;
        let following = last.checked_sub(name)?;
        Some(Self((u64::from(preceding) << 32) | u64::from(following)))
    }

    fn is_single(&self) -> bool {
        self.0 == 0
    }

    fn range(self, name: u32) -> Option<std::ops::RangeInclusive<u32>> {
        if self == Self::MISSING {
            return Some(name..=name);
        }
        let first = name.checked_sub((self.0 >> 32) as u32)?;
        let last = name.checked_add(self.0 as u32)?;
        Some(first..=last)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FileSymbols {
    digest: String,
    language: String,
    containers: Box<[SharedString]>,
    records: Box<[Record]>,
}

impl Record {
    fn no_signature(signature: &u64) -> bool {
        *signature == 0
    }

    fn offsets(&self) -> Range<usize> {
        self.range.start as usize..self.range.end as usize
    }
}

struct IndexedFile {
    path: ProjectPath,
    revision: Revision,
    ignored: bool,
    data: Arc<FileSymbols>,
    // Never serialized. A reloaded cache can suggest a target but cannot
    // attest to the parser instance or to the structure of this declaration.
    parsed_language: Option<std::sync::Weak<Language>>,
}

#[derive(Clone, Default)]
pub struct SymbolSnapshot {
    versions: Arc<HashMap<WorktreeId, AnalysisVersion>>,
    segments: Vec<Arc<Segment>>,
    invalid: Arc<HashSet<ProjectPath>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchPurpose {
    Navigation,
    Excerpt,
}

impl SymbolSnapshot {
    pub fn search(&self, query: SymbolQuery<'_>, cancelled: &AtomicBool) -> Vec<SymbolMatch> {
        names::search(self, query, SearchPurpose::Navigation, cancelled, |_| true)
    }

    // A top-N name search cannot distinguish an unindexed file from a file
    // without the requested declaration. Only the latter may skip cold discovery.
    pub(crate) fn declaration_presence(
        &self,
        tree: &worktree::Snapshot,
        extension: &str,
        name: &str,
    ) -> HashMap<ProjectEntryId, bool> {
        if !self
            .versions
            .get(&tree.id())
            .is_some_and(AnalysisVersion::is_live)
        {
            return HashMap::default();
        }
        self.segments
            .iter()
            .filter(|segment| segment.root == tree.id())
            .flat_map(|segment| &segment.files)
            .filter(|file| {
                !file.ignored
                    && file.path.path.extension() == Some(extension)
                    && !self.invalid.contains(&file.path)
            })
            .filter_map(|file| {
                let entry = tree.entry_for_path(&file.path.path)?;
                let revision = &file.revision;
                (entry.id == revision.id
                    && entry.inode == revision.inode
                    && entry.mtime == revision.mtime
                    && entry.size == revision.size)
                    .then(|| {
                        (
                            entry.id,
                            file.data
                                .records
                                .iter()
                                .any(|record| record.name.as_str() == name),
                        )
                    })
            })
            .collect()
    }
}

/// The destination is checked again in the window update that applies the
/// selection. The worktree or the language can change without a text edit.
pub struct ResolvedDeclaration {
    inputs: Option<AnalysisVersion>,
    project: Entity<Project>,
    buffer: Entity<language::Buffer>,
    path: ProjectPath,
    include_ignored: bool,
    version: clock::Global,
    language: Option<Arc<Language>>,
    encoding: &'static encoding_rs::Encoding,
    line_ending: language::LineEnding,
    has_bom: bool,
    entry: Option<(ProjectEntryId, u64)>,
    disk_state: language::DiskState,
    range: Range<usize>,
    pub reused_index: bool,
    pub syntax_wait: Duration,
}

impl ResolvedDeclaration {
    pub fn buffer(&self) -> &Entity<language::Buffer> {
        &self.buffer
    }

    pub fn current_range(&self, cx: &App) -> Option<Range<usize>> {
        let project = self.project.read(cx);
        let buffer = self.buffer.read(cx);
        let file = buffer.file()?;
        if self
            .inputs
            .as_ref()
            .is_some_and(|version| !version.is_current(project, cx))
            || file.disk_state().is_deleted()
            || file.disk_state() != self.disk_state
            || file.is_private()
            || ProjectPath::from_file(file.as_ref(), cx) != self.path
            || buffer.version() != self.version
            || buffer.language().map(Arc::as_ptr) != self.language.as_ref().map(Arc::as_ptr)
            || buffer.encoding() != self.encoding
            || buffer.has_bom() != self.has_bom
            || buffer.line_ending() != self.line_ending
            || project.get_open_buffer(&self.path, cx).as_ref() != Some(&self.buffer)
            || !can_navigate(project, &self.path, self.include_ignored, cx)
        {
            return None;
        }
        if let Some((id, inode)) = self.entry {
            let current = project.entry_for_path(&self.path, cx)?;
            if (current.id, current.inode) != (id, inode)
                || worktree::File::from_dyn(Some(file))?.project_entry_id() != Some(id)
            {
                return None;
            }
            // File events precede the buffer reload. The text version alone
            // cannot detect that interval or a same-path replacement.
            if file.as_local().is_some()
                && (self.disk_state.mtime() != current.mtime
                    || self.disk_state.size() != Some(current.size)
                    || buffer.saved_mtime() != current.mtime
                    || (self.reused_index && buffer.has_conflict()))
            {
                return None;
            }
        }
        Some(self.range.clone())
    }
}

impl SymbolSnapshot {
    fn proves_declaration(
        &self,
        symbol: &IndexedSymbol,
        snapshot: &language::BufferSnapshot,
        entry: ProjectEntryId,
    ) -> bool {
        let Some(language) = snapshot.language() else {
            return false;
        };
        let Some(file) = self
            .segments
            .iter()
            .filter(|segment| segment.root == symbol.path.worktree_id)
            .flat_map(|segment| &segment.files)
            .find(|file| file.revision.id == entry && file.path == symbol.path)
        else {
            return false;
        };
        if !file
            .parsed_language
            .as_ref()
            .is_some_and(|parser| parser.ptr_eq(&Arc::downgrade(language)))
            || snapshot.len() as u64 != file.revision.size
            || self.invalid.contains(&symbol.path)
        {
            return false;
        }

        // Records are ordered by byte offset. A name alone does not identify
        // an overload, and a disk cache entry cannot supply this proof.
        let records = &file.data.records;
        let start =
            records.partition_point(|record| (record.range.start as usize) < symbol.range.start);
        records
            .iter()
            .skip(start)
            .take_while(|record| record.range.start as usize == symbol.range.start)
            .any(|record| {
                record.offsets() == symbol.range
                    && record.name == symbol.name
                    && SymbolKind::from_proto(record.kind) == symbol.kind
                    && record.signature == symbol.signature
                    && file.data.containers.get(record.container as usize)
                        == Some(&symbol.container)
                    && symbol.point == text::PointUtf16::new(record.row, record.column)
            })
            && cache::matches_text(&file.data.digest, snapshot)
    }
}

pub struct SymbolIndex {
    project: Entity<Project>,
    snapshot: SymbolSnapshot,
    progress: IndexProgress,
    scans: HashMap<WorktreeId, RootScan>,
    generation: u64,
    permits: Arc<Semaphore>,
    load_cache: bool,
    language_watch: Option<Task<()>>,
    priority: Arc<Mutex<String>>,
    include_ignored: bool,
    cache_directory: Option<PathBuf>,
}

impl SymbolIndex {
    /// A project can outlive a window move. The index owns the project, so
    /// the reverse link must not keep either entity alive after the last view.
    pub fn shared(project: Entity<Project>, cx: &mut App) -> Entity<Self> {
        if let Some(index) = project
            .read(cx)
            .symbol_index
            .as_ref()
            .and_then(|index| index.upgrade())
        {
            return index;
        }
        let index = cx.new(|cx| Self::new(project.clone(), cx));
        project.update(cx, |project, _| {
            project.symbol_index = Some(index.downgrade())
        });
        index
    }

    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let cache_directory = (!project.read(cx).fs().is_fake()
            && TrustedWorktrees::try_get_global(cx).is_some())
        .then(|| paths::temp_dir().join("symbol-index"));
        Self::with_cache_directory(project, cache_directory, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_cache(
        project: Entity<Project>,
        directory: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_cache_directory(project, Some(directory), cx)
    }

    fn with_cache_directory(
        project: Entity<Project>,
        cache_directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut index = Self {
            project: project.clone(),
            snapshot: SymbolSnapshot::default(),
            progress: IndexProgress::default(),
            scans: HashMap::default(),
            generation: 0,
            permits: Arc::new(Semaphore::new(
                cx.background_executor()
                    .num_cpus()
                    .saturating_sub(1)
                    .clamp(1, 6),
            )),
            load_cache: true,
            language_watch: None,
            priority: Arc::default(),
            include_ignored: false,
            cache_directory,
        };
        if !project.read(cx).is_local() {
            return index;
        }

        Self::observe_inputs(&project, cx);
        cx.subscribe(&project, |index, _, event, cx| match event {
            Event::WorktreeUpdatedEntries(root, changes) if !changes.is_empty() => {
                if index.scans.get(root).is_some_and(|scan| scan.cancelled) {
                    return;
                }
                let Some(handle) = index.project.read(cx).worktree_for_id(*root, cx) else {
                    return;
                };
                if changes.iter().any(|(path, _, change)| {
                    *change != crate::PathChange::Loaded && RootInputs::is_build_file(path)
                }) && let Some(scan) = index.scans.get(root)
                {
                    scan.inputs.version.retire();
                }
                let tree = handle.read(cx);
                let invalid = Arc::make_mut(&mut index.snapshot.invalid);
                let mut files_only = true;
                for (path, _, change) in changes.iter() {
                    if *change == crate::PathChange::Removed
                        || !tree
                            .entry_for_path(path)
                            .is_some_and(|entry| entry.is_file())
                        || matches!(
                            path.file_name(),
                            Some(".gitignore" | ".ignore" | ".gitmodules" | "settings.json")
                        )
                    {
                        files_only = false;
                    }
                    invalid.insert(ProjectPath {
                        worktree_id: *root,
                        path: path.clone(),
                    });
                }
                if !files_only {
                    for file in index
                        .snapshot
                        .segments
                        .iter()
                        .filter(|segment| segment.root == *root)
                        .flat_map(|segment| &segment.files)
                    {
                        if file.path.path.ancestors().any(|ancestor| {
                            invalid.contains(&ProjectPath {
                                worktree_id: *root,
                                path: ancestor.into(),
                            })
                        }) {
                            invalid.insert(file.path.clone());
                        }
                    }
                }
                index.schedule_root(*root, files_only, cx);
            }
            Event::BufferEdited { buffer_id, .. } => {
                let path = index
                    .project
                    .read(cx)
                    .buffer_for_id(*buffer_id, cx)
                    .and_then(|buffer| {
                        Some(ProjectPath::from_file(buffer.read(cx).file()?.as_ref(), cx))
                    });
                if let Some(path) = path
                    && RootInputs::is_build_file(&path.path)
                {
                    index.invalidate_root(path.worktree_id, cx);
                }
            }
            Event::WorktreeRemoved(root) => index.remove_root(*root, cx),
            Event::WorktreeAdded(root) => index.schedule_root(*root, false, cx),
            Event::WorktreePathsChanged { .. } => index.schedule(cx),
            _ => {}
        })
        .detach();

        let registry = project.read(cx).languages().clone();
        let mut events = registry.subscribe();
        let mut reload = registry.reload_count();
        index.language_watch = Some(cx.spawn(async move |index, cx| {
            while events.recv().await.is_some() {
                let current = registry.reload_count();
                if current == reload {
                    continue;
                }
                reload = current;
                if index
                    .update(cx, |index, cx| {
                        for scan in index.scans.values() {
                            scan.inputs.version.retire();
                        }
                        index.snapshot = SymbolSnapshot::default();
                        index.load_cache = false;
                        index.schedule(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        index.schedule(cx);
        index
    }

    pub fn prioritize(&self, query: &str) {
        if self.progress.building {
            *self.priority.lock() = query.to_lowercase();
            if !query.is_empty() {
                for scan in self.scans.values() {
                    if let Some(wake) = scan.wake.lock().take()
                        && wake.send(()).is_err()
                    {
                        log::trace!("Initial symbol scan already started");
                    }
                }
            }
        }
    }

    pub fn roots(&self) -> Vec<RootProgress> {
        let mut roots = self
            .scans
            .iter()
            .map(|(&id, scan)| scan.status(id))
            .collect::<Vec<_>>();
        roots.sort_unstable_by_key(|root| root.worktree_id);
        roots
    }

    pub fn root_progress(&self, id: WorktreeId) -> Option<RootProgress> {
        self.scans.get(&id).map(|scan| scan.status(id))
    }

    pub fn cancel_root(&mut self, id: WorktreeId, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(scan) = self.scans.get_mut(&id) else {
            return false;
        };
        if scan.generation != generation || !scan.progress.building {
            return false;
        }
        scan.lease.store(false, Ordering::Release);
        scan.cancel_cache_write();
        scan.inputs.version.retire();
        scan.task.take();
        scan.wake.lock().take();
        scan.cancelled = true;
        scan.ready = false;
        scan.progress = IndexProgress::default();
        self.snapshot.segments.retain(|segment| segment.root != id);
        Arc::make_mut(&mut self.snapshot.invalid).retain(|path| path.worktree_id != id);
        self.update_progress(cx);
        true
    }

    pub fn retry_root(&mut self, id: WorktreeId, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(status) = self.root_progress(id) else {
            return false;
        };
        if status.generation != generation
            || status.progress.building
            || !matches!(
                status.state,
                RootIndexState::Cancelled | RootIndexState::Failed | RootIndexState::Partial
            )
        {
            return false;
        }
        if let Some(scan) = self.scans.get_mut(&id) {
            scan.cancelled = false;
        }
        self.schedule_root(id, false, cx);
        self.scans.contains_key(&id)
    }

    pub fn progress(&self) -> IndexProgress {
        self.progress
    }
    pub fn snapshot(&self) -> SymbolSnapshot {
        self.snapshot.clone()
    }

    pub fn resolve_in_buffer(
        &self,
        symbol: IndexedSymbol,
        buffer: Entity<language::Buffer>,
        include_ignored: bool,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Option<ResolvedDeclaration>>> {
        let project = self.project.read(cx);
        if !can_navigate(project, &symbol.path, include_ignored, cx)
            || project.get_open_buffer(&symbol.path, cx).as_ref() != Some(&buffer)
        {
            return Task::ready(Ok(None));
        }
        let entry = project
            .entry_for_path(&symbol.path, cx)
            .map(|entry| (entry.id, entry.inode));
        let inputs = self
            .snapshot
            .versions
            .get(&symbol.path.worktree_id)
            .cloned();
        if inputs
            .as_ref()
            .is_some_and(|version| !version.is_current(project, cx))
        {
            return Task::ready(Ok(None));
        }
        language::Buffer::ensure_syntax(&buffer, cx);
        let target = buffer.read(cx);
        let Some(file) = target.file() else {
            return Task::ready(Ok(None));
        };
        let mut destination = ResolvedDeclaration {
            inputs,
            project: self.project.clone(),
            path: symbol.path.clone(),
            include_ignored,
            language: target.language().cloned(),
            encoding: target.encoding(),
            line_ending: target.line_ending(),
            has_bom: target.has_bom(),
            version: target.version(),
            entry,
            disk_state: file.disk_state(),
            buffer: buffer.clone(),
            range: symbol.range.clone(),
            reused_index: false,
            syntax_wait: Duration::ZERO,
        };
        let proof = entry
            .filter(|_| {
                !target.is_dirty()
                    && !target.has_bom()
                    && target.encoding() == encoding_rs::UTF_8
                    && target.line_ending() == language::LineEnding::Unix
                    && target.file().is_some_and(|file| file.as_local().is_some())
            })
            .map(|(id, _)| (self.snapshot(), target.snapshot(), id));
        let idle = target.parsing_idle();
        cx.spawn(async move |_, cx| {
            if let Some((index, snapshot, entry)) = proof {
                let candidate = symbol.clone();
                destination.reused_index = cx
                    .background_spawn(async move {
                        index.proves_declaration(&candidate, &snapshot, entry)
                    })
                    .await;
            }
            if !destination.reused_index {
                let started = std::time::Instant::now();
                idle.await;
                destination.syntax_wait = started.elapsed();
                if cx.update(|cx| destination.current_range(cx)).is_none() {
                    return Ok(None);
                }
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                let Some(range) = cx
                    .background_spawn(async move { symbol.resolve(&snapshot) })
                    .await?
                else {
                    return Ok(None);
                };
                destination.range = range;
            }
            Ok(cx
                .update(|cx| destination.current_range(cx))
                .map(|_| destination))
        })
    }

    pub fn include_ignored(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.include_ignored != enabled && self.project.read(cx).is_local() {
            self.include_ignored = enabled;
            self.schedule(cx);
        }
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        let roots = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .filter(|tree| tree.read(cx).is_local())
            .map(|tree| tree.read(cx).id())
            .collect::<HashSet<_>>();
        self.scans.retain(|root, _| roots.contains(root));
        Arc::make_mut(&mut self.snapshot.versions).retain(|root, _| roots.contains(root));
        self.snapshot
            .segments
            .retain(|segment| roots.contains(&segment.root));
        Arc::make_mut(&mut self.snapshot.invalid).retain(|path| roots.contains(&path.worktree_id));
        for root in roots {
            self.schedule_root(root, false, cx);
        }
        self.update_progress(cx);
    }

    fn remove_root(&mut self, root: WorktreeId, cx: &mut Context<Self>) {
        self.scans.remove(&root);
        Arc::make_mut(&mut self.snapshot.versions).remove(&root);
        self.snapshot
            .segments
            .retain(|segment| segment.root != root);
        Arc::make_mut(&mut self.snapshot.invalid).retain(|path| path.worktree_id != root);
        self.update_progress(cx);
    }

    fn update_progress(&mut self, cx: &mut Context<Self>) {
        let mut total = IndexProgress::default();
        for scan in self.scans.values() {
            let progress = scan.progress;
            total.building |= progress.building;
            total.total += progress.total;
            total.reused += progress.reused;
            total.parsed += progress.parsed;
            total.skipped += progress.skipped;
            total.declarations += progress.declarations;
        }
        self.progress = total;
        cx.notify();
    }

    fn schedule_root(&mut self, id: WorktreeId, files_only: bool, cx: &mut Context<Self>) {
        let Some(root) = self
            .project
            .read(cx)
            .worktree_for_id(id, cx)
            .filter(|root| root.read(cx).is_visible() && root.read(cx).is_local())
        else {
            self.remove_root(id, cx);
            return;
        };
        if self.scans.get(&id).is_some_and(|scan| scan.cancelled) {
            return;
        }
        self.generation += 1;
        if !self.progress.building {
            for scan in self.scans.values_mut() {
                scan.progress.reused += scan.progress.parsed;
                scan.progress.parsed = 0;
            }
        }
        let previous = self.scans.get(&id);
        let inputs = if let Some(scan) = previous.filter(|scan| scan.inputs.matches_tree(&root, cx))
        {
            scan.inputs.clone()
        } else {
            if let Some(scan) = previous {
                scan.inputs.version.retire();
            }
            let inputs = std::rc::Rc::new(RootInputs::capture(self.project.read(cx), &root, cx));
            // Keep the retired version on the old segments until the worker
            // proves which entries are still eligible. Reuse is private to
            // the worker, even if another edit interrupts this pass.
            Arc::make_mut(&mut self.snapshot.versions)
                .entry(id)
                .or_insert_with(|| inputs.version.clone());
            inputs
        };
        // A retained segment can consist entirely of files that are being
        // replaced. Do not advertise results a query cannot see.
        let published = self
            .snapshot
            .versions
            .get(&id)
            .is_some_and(AnalysisVersion::is_live)
            && (self.snapshot.invalid.is_empty()
                || self.snapshot.segments.iter().any(|segment| {
                    segment.root == id
                        && segment
                            .files
                            .iter()
                            .any(|file| !self.snapshot.invalid.contains(&file.path))
                }));
        let incremental = files_only && previous.is_some_and(|scan| scan.ready);
        let mut progress = previous
            .filter(|_| published)
            .map(|scan| scan.progress)
            .unwrap_or_default();
        progress.building = true;
        let lease = Arc::new(AtomicBool::new(true));
        let active = lease.clone();
        // Claim the destination before the debounce and the worktree scan. A
        // slow window must not become the newest writer by finishing last.
        let cache_write = self.cache_directory.as_ref().map(|directory| {
            cache::WriteLease::new(cache::path(directory, &root.read(cx).abs_path()))
        });
        let initial = !self
            .snapshot
            .segments
            .iter()
            .any(|segment| segment.root == id);
        let (wake, demand) = futures::channel::oneshot::channel();
        let task = cx.spawn(async move |index, cx| {
            let delay = cx.background_executor().timer(Duration::from_millis(120));
            if initial {
                // An explicit search may bypass startup coalescing, never the
                // worktree scan, permission checks, or debounce of later edits.
                futures::pin_mut!(delay);
                drop(futures::future::select(delay, demand).await);
            } else {
                delay.await;
            }
            let ready = root.read_with(cx, |tree, _| {
                tree.as_local().map(|local| local.scan_complete())
            });
            if let Some(ready) = ready {
                ready.await;
            }
            let Ok(Some(source)) = index.read_with(cx, |this, cx| {
                let project = this.project.read(cx);
                if !active.load(Ordering::Acquire)
                    || project.worktree_for_id(id, cx).as_ref() != Some(&root)
                    || !root.read(cx).is_visible()
                {
                    return None;
                }
                let scan = this.scans.get(&id)?;
                let restricted =
                    TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
                        || TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
                            trust
                                .read(cx)
                                .worktree_trust_version(&project.worktree_store(), id, cx)
                                .is_none()
                        });
                let previous = SymbolSnapshot {
                    versions: Arc::default(),
                    segments: this
                        .snapshot
                        .segments
                        .iter()
                        .filter(|segment| segment.root == id)
                        .cloned()
                        .collect(),
                    invalid: Arc::new(
                        this.snapshot
                            .invalid
                            .iter()
                            .filter(|path| path.worktree_id == id)
                            .cloned()
                            .collect(),
                    ),
                };
                Some(Source {
                    policies: scan.inputs.supplemental_policies(root.read(cx)),
                    priority: this.priority.clone(),
                    cache_write: (!restricted).then(|| scan.cache_write.clone()).flatten(),
                    load_cache: this.load_cache,
                    files_only: incremental && previous.invalid.len() <= FILES_PER_SEGMENT,
                    permits: this.permits.clone(),
                    root: root.read(cx).snapshot(),
                    fs: project.fs().clone(),
                    registry: project.languages().clone(),
                    previous,
                    include_ignored: this.include_ignored,
                })
            }) else {
                return;
            };
            let first_load = source.previous.segments.is_empty();
            let executor = cx.background_executor().clone();
            let (sender, receiver) = async_channel::bounded(2);
            let task = cx.background_spawn(async move { source.build(executor, sender).await });
            let mut next = Vec::new();
            while let Ok((segment, progress)) = receiver.recv().await {
                if let Some(segment) = segment {
                    next.push(segment);
                }
                // An established root stays searchable as a unit. Other roots can
                // finish, be searched and accept edits while this one is scanning.
                if !first_load && progress.building {
                    continue;
                }
                let Ok(true) = index.update(cx, |this, cx| {
                    let Some(scan) = this.scans.get_mut(&id).filter(|scan| {
                        Arc::ptr_eq(&active, &scan.lease) && active.load(Ordering::Acquire)
                    }) else {
                        return false;
                    };
                    if this
                        .snapshot
                        .versions
                        .get(&id)
                        .is_none_or(|version| !version.is_live())
                    {
                        Arc::make_mut(&mut this.snapshot.versions)
                            .insert(id, scan.inputs.version.clone());
                    }
                    this.snapshot.segments.retain(|segment| segment.root != id);
                    this.snapshot.segments.extend(next.iter().cloned());
                    scan.progress = progress;
                    if !progress.building {
                        scan.ready = progress.skipped == 0;
                        Arc::make_mut(&mut this.snapshot.invalid)
                            .retain(|path| path.worktree_id != id);
                        if this.scans.values().all(|scan| !scan.progress.building) {
                            this.load_cache = true;
                        }
                    }
                    this.update_progress(cx);
                    true
                }) else {
                    return;
                };
            }
            task.await;
        });
        self.scans.insert(
            id,
            RootScan {
                inputs,
                cache_write,
                generation: self.generation,
                cancelled: false,
                wake: Mutex::new(initial.then_some(wake)),
                lease,
                progress,
                ready: incremental,
                task: Some(task),
            },
        );
        self.update_progress(cx);
    }
}

struct RootScan {
    inputs: std::rc::Rc<RootInputs>,
    cache_write: Option<Arc<cache::WriteLease>>,
    generation: u64,
    cancelled: bool,
    wake: Mutex<Option<futures::channel::oneshot::Sender<()>>>,
    lease: Arc<AtomicBool>,
    progress: IndexProgress,
    ready: bool,
    task: Option<Task<()>>,
}

impl RootScan {
    fn cancel_cache_write(&self) {
        if let Some(lease) = &self.cache_write {
            lease.cancel();
        }
    }

    fn status(&self, worktree_id: WorktreeId) -> RootProgress {
        let progress = self.progress;
        let usable = progress.parsed + progress.reused > 0;
        let state = if self.cancelled {
            RootIndexState::Cancelled
        } else if progress.building && !usable {
            RootIndexState::Scanning
        } else if progress.building || (progress.skipped > 0 && usable) {
            RootIndexState::Partial
        } else if progress.skipped > 0 {
            RootIndexState::Failed
        } else {
            RootIndexState::Ready
        };
        RootProgress {
            worktree_id,
            generation: self.generation,
            state,
            progress,
        }
    }
}

impl Drop for RootScan {
    fn drop(&mut self) {
        self.lease.store(false, Ordering::Release);
        self.cancel_cache_write();
    }
}

struct Source {
    policies: Vec<(Arc<RelPath>, crate::WorktreeSettings)>,
    priority: Arc<Mutex<String>>,
    cache_write: Option<Arc<cache::WriteLease>>,
    load_cache: bool,
    permits: Arc<Semaphore>,
    root: worktree::Snapshot,
    files_only: bool,
    fs: Arc<dyn Fs>,
    registry: Arc<LanguageRegistry>,
    previous: SymbolSnapshot,
    include_ignored: bool,
}

struct Input {
    path: ProjectPath,
    revision: Revision,
    ignored: bool,
    language: Option<Arc<Language>>,
}

fn permitted_ancestors(tree: &worktree::Snapshot, path: &RelPath) -> bool {
    path.ancestors().skip(1).all(|part| {
        tree.entry_for_path(part).is_none_or(|entry| {
            entry.canonical_path.is_none() && !entry.is_external && !entry.is_private
        })
    })
}

pub(crate) fn directory_policies(
    id: WorktreeId,
    cx: &App,
) -> Vec<(Arc<RelPath>, crate::WorktreeSettings)> {
    use settings::{Settings as _, SettingsLocation, SettingsStore};
    let global = crate::WorktreeSettings::get_global(cx);
    let mut policies = vec![(RelPath::empty_arc(), global.clone())];
    for scope in std::iter::once(RelPath::empty_arc()).chain(
        cx.global::<SettingsStore>()
            .local_settings(id)
            .filter_map(|(scope, _)| (!scope.is_empty()).then_some(scope)),
    ) {
        let settings = crate::WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: id,
                path: &scope,
            }),
            cx,
        );
        if settings != global {
            policies.push((scope, settings.clone()));
        }
    }
    policies
}

fn navigable_path(settings: &crate::WorktreeSettings, path: &RelPath) -> bool {
    !settings.is_path_private(path) && !settings.is_path_excluded(path)
}

/// Capture the same navigation rules used at selection before truncating
/// matches. Trust to execute tools is independent of browsing local names.
pub fn navigation_scope(
    project: &Project,
    include_ignored: bool,
    cx: &App,
) -> impl Fn(&ProjectPath) -> bool + Send + Sync + 'static + use<> {
    let roots = project
        .visible_worktrees(cx)
        .map(|handle| {
            let tree = handle.read(cx);
            let policies = tree.is_local().then(|| directory_policies(tree.id(), cx));
            (tree.id(), (tree.snapshot(), policies))
        })
        .collect::<HashMap<_, _>>();
    let unlisted = project
        .opened_buffers(cx)
        .into_iter()
        .filter_map(|handle| {
            let path = ProjectPath::from_file(handle.read(cx).file()?.as_ref(), cx);
            (project.entry_for_path(&path, cx).is_none()
                && can_navigate(project, &path, include_ignored, cx))
            .then_some(path)
        })
        .collect::<HashSet<_>>();
    move |path| {
        let Some((tree, policies)) = roots.get(&path.worktree_id) else {
            return false;
        };
        let Some(entry) = tree.entry_for_path(&path.path) else {
            return unlisted.contains(path);
        };
        eligible(entry, include_ignored)
            && permitted_ancestors(tree, &path.path)
            && policies.as_ref().is_none_or(|policies| {
                policies.iter().all(|(scope, settings)| {
                    !path.path.starts_with(scope) || navigable_path(settings, &path.path)
                })
            })
    }
}

fn navigation_settings_allow(tree: &worktree::Worktree, path: &ProjectPath, cx: &App) -> bool {
    use settings::Settings as _;

    // A settings update can invalidate existing index hits before the scan
    // publishes the new flags, including in a parent directory.
    let allowed = |settings: &crate::WorktreeSettings| navigable_path(settings, &path.path);
    !tree.is_local()
        || (allowed(crate::WorktreeSettings::get_global(cx))
            && path.path.ancestors().all(|ancestor| {
                allowed(crate::WorktreeSettings::get(
                    Some(settings::SettingsLocation {
                        worktree_id: path.worktree_id,
                        path: ancestor,
                    }),
                    cx,
                ))
            }))
}

/// Scope labels reveal directory names before any file has been selected.
pub fn can_navigate_directory(project: &Project, path: &ProjectPath, cx: &App) -> bool {
    let Some(tree) = project.worktree_for_id(path.worktree_id, cx) else {
        return false;
    };
    let tree = tree.read(cx);
    tree.is_visible()
        && tree.is_local()
        && navigation_settings_allow(tree, path, cx)
        && path.path.ancestors().all(|ancestor| {
            tree.entry_for_path(ancestor).is_some_and(|entry| {
                entry.is_dir()
                    && !entry.is_private
                    && !entry.is_external
                    && entry.canonical_path.is_none()
            })
        })
}

/// Apply the same visibility rules to fresh files, live overlays and reopened targets.
pub fn can_navigate(
    project: &Project,
    path: &ProjectPath,
    include_ignored: bool,
    cx: &App,
) -> bool {
    let Some(tree) = project.worktree_for_id(path.worktree_id, cx) else {
        return false;
    };
    let tree = tree.read(cx);
    if !tree.is_visible()
        || !permitted_ancestors(&tree.snapshot(), &path.path)
        || !navigation_settings_allow(tree, path, cx)
    {
        return false;
    }
    if let Some(entry) = tree.entry_for_path(&path.path) {
        return eligible(entry, include_ignored);
    }
    let Some(local) = tree.as_local() else {
        return false;
    };
    let settings = local.settings();
    project.get_open_buffer(path, cx).is_some_and(|buffer| {
        buffer
            .read(cx)
            .file()
            .is_some_and(|file| !file.disk_state().is_deleted() && !file.is_private())
    }) && !settings.is_path_excluded(&path.path)
        && !settings.is_path_private(&path.path)
        && (include_ignored
            || !tree.is_path_ignored(&path.path)
            || settings.is_path_always_included(&path.path, false))
}

/// Analysis can expose the surrounding source. Apply current path policies even
/// when a worktree entry or an already open buffer predates those policies.
pub fn can_inspect_source(project: &Project, path: &ProjectPath, writable: bool, cx: &App) -> bool {
    !project.is_shared()
        && !project.is_disconnected(cx)
        && (!writable || (project.is_local() && !project.is_read_only(cx)))
        && project
            .absolute_path(path, cx)
            .is_some_and(|absolute| !project.is_generated_java(&absolute))
        && can_inspect_worktree_source(&project.worktree_store(), path, writable, cx)
}

pub(crate) fn can_inspect_worktree_source(
    store: &Entity<crate::worktree_store::WorktreeStore>,
    path: &ProjectPath,
    writable: bool,
    cx: &App,
) -> bool {
    store
        .read(cx)
        .worktree_for_id(path.worktree_id, cx)
        .and_then(|tree| tree.read(cx).entry_for_path(&path.path))
        .is_some_and(|entry| eligible(entry, false))
        && visible_source_prefix(store, path, &path.path, writable, cx)
}

/// A language service can name a file below an unloaded directory. Only
/// metadata for an already visible, permitted ancestor may be expanded.
/// The final entry still has to pass the full source checks before reading.
pub(crate) fn pending_source_directory(
    project: &Project,
    path: &ProjectPath,
    cx: &App,
) -> Option<ProjectEntryId> {
    let tree = project.worktree_for_id(path.worktree_id, cx)?.read(cx);
    if !project.is_local()
        || project.is_shared()
        || project.is_disconnected(cx)
        || tree.entry_for_path(&path.path).is_some()
        || project.is_generated_java(&tree.absolutize(&path.path))
    {
        return None;
    }
    let parent = path
        .path
        .ancestors()
        .skip(1)
        .find_map(|part| tree.entry_for_path(part))?;
    (parent.kind.is_unloaded()
        && visible_source_prefix(&project.worktree_store(), path, &parent.path, false, cx))
    .then_some(parent.id)
}

/// The manifest itself may be absent. Check its policy and every existing
/// directory before using metadata to distinguish absence from exclusion.
pub(crate) fn can_check_manifest(project: &Project, path: &ProjectPath, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && !project.is_disconnected(cx)
        && path.path.parent().is_some_and(|parent| {
            visible_source_prefix(&project.worktree_store(), path, parent, false, cx)
        })
}

pub(crate) fn visible_source_settings(
    settings: &crate::WorktreeSettings,
    path: &RelPath,
    writable: bool,
) -> bool {
    !settings.is_path_private(path)
        && !settings.is_path_excluded(path)
        && !settings.is_path_hidden(path)
        && (!writable || !settings.is_path_read_only(path))
}

fn visible_source_entry(entry: &Entry) -> bool {
    !entry.is_external
        && !entry.is_private
        && !entry.is_hidden
        && !entry.is_ignored
        && !entry.is_fifo
        && entry.canonical_path.is_none()
}

/// Capture source visibility before ranking on a worker. The caller still
/// checks can_inspect_source against the live project before using any result.
pub fn source_scope(
    project: &Project,
    id: WorktreeId,
    cx: &App,
) -> Option<impl Fn(&ProjectPath) -> bool + Send + Sync + 'static + use<>> {
    captured_source_scope(project, id, false, cx)
}

fn captured_source_scope(
    project: &Project,
    id: WorktreeId,
    directory: bool,
    cx: &App,
) -> Option<impl Fn(&ProjectPath) -> bool + Send + Sync + 'static + use<>> {
    let store = project.worktree_store();
    let tree = project.worktree_for_id(id, cx)?;
    let tree = tree.read(cx);
    if project.is_shared()
        || project.is_disconnected(cx)
        || !tree.is_local()
        || !tree.is_visible()
        || TrustedWorktrees::has_restricted_worktrees(&store, cx)
    {
        return None;
    }
    let root = tree.abs_path();
    let nested = store
        .read(cx)
        .worktrees()
        .filter_map(|other| {
            let other = other.read(cx);
            (other.id() != id && other.abs_path().starts_with(root.as_ref()))
                .then(|| other.abs_path())
        })
        .collect::<Vec<_>>();
    let generated = project
        .generated_java_directories()
        .filter(|directory| directory.starts_with(root.as_ref()) || root.starts_with(directory))
        .map(|directory| directory.to_path_buf())
        .collect::<Vec<_>>();
    let policies = directory_policies(id, cx);
    let tree = tree.snapshot();
    // A worktree walk visits siblings together. Retain just the last parent
    // in this immutable snapshot, never a file's authorization or a live grant.
    let last_parent = Mutex::new(None::<(Arc<RelPath>, bool)>);
    Some(move |path: &ProjectPath| {
        if path.worktree_id != id || path.path.as_unix_str().chars().any(char::is_control) {
            return false;
        }
        let check_generated =
            (directory || path.path.extension() == Some("java")) && !generated.is_empty();
        if !nested.is_empty() || check_generated {
            let absolute = root.join(path.path.as_std_path());
            if nested.iter().any(|root| absolute.starts_with(root))
                || (check_generated && generated.iter().any(|root| absolute.starts_with(root)))
            {
                return false;
            }
        }
        if !tree.entry_for_path(&path.path).is_some_and(|entry| {
            let kind = if directory {
                entry.kind.is_unloaded()
            } else {
                eligible(entry, false)
            };
            kind && visible_source_entry(entry)
        }) {
            return false;
        }
        if let Some(parent) = path.path.parent() {
            let mut cached = last_parent.lock();
            if let Some((previous, allowed)) = cached.as_ref()
                && previous.as_ref() == parent
            {
                if !allowed {
                    return false;
                }
            } else {
                let Some(directory) = tree.entry_for_path(parent) else {
                    return false;
                };
                let allowed = visible_source_entry(directory)
                    && parent
                        .ancestors()
                        .skip(1)
                        .all(|part| tree.entry_for_path(part).is_some_and(visible_source_entry))
                    && policies.iter().all(|(scope, policy)| {
                        !parent.starts_with(scope) || visible_source_settings(policy, parent, false)
                    });
                *cached = Some((directory.path.clone(), allowed));
                if !allowed {
                    return false;
                }
            }
        }
        policies.iter().all(|(scope, policy)| {
            if !path.path.starts_with(scope) {
                return true;
            }
            // A setting scoped to this exact path was not checked on its parent.
            if &path.path == scope {
                return visible_source_settings(policy, &path.path, false);
            }
            !policy.private_files.is_match(&path.path)
                && !policy.file_scan_exclusions.is_match(&path.path)
                && !policy.hidden_files.is_match(&path.path)
        })
    })
}

/// Expand only metadata which an explicit inspection needs. This follows the
/// worktree's deferred scan mechanism, without expanding the user's project tree.
pub fn prepare_inspection_sources(
    project: &Entity<Project>,
    include: impl Fn(WorktreeId, &std::path::Path, &RelPath) -> bool + Send + Sync + 'static,
    cx: &App,
) -> Task<anyhow::Result<bool>> {
    prepare_sources_for_tree(project, None, include, cx)
}

pub(crate) fn prepare_sources_for_tree(
    project: &Entity<Project>,
    tree: Option<WorktreeId>,
    include: impl Fn(WorktreeId, &std::path::Path, &RelPath) -> bool + Send + Sync + 'static,
    cx: &App,
) -> Task<anyhow::Result<bool>> {
    use anyhow::{Context as _, ensure};
    let changed = i18n::t("Analysis target is no longer available");
    let trust = |project: &Project, id: WorktreeId, cx: &App| {
        if let Some(store) = TrustedWorktrees::try_get_global(cx) {
            let revision =
                store
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), id, cx)?;
            Some(Some((store.entity_id(), revision)))
        } else {
            Some(None)
        }
    };
    let roots = project
        .read(cx)
        .visible_worktrees(cx)
        .filter(|candidate| tree.is_none_or(|id| candidate.read(cx).id() == id))
        .filter_map(|tree| {
            let owner = tree.read(cx);
            if !owner.is_local()
                || owner.is_single_file()
                || (owner.completed_scan_id() == owner.scan_id()
                    && owner.snapshot().deferred_scan_dir_count() == 0)
            {
                return None;
            }
            let id = owner.id();
            Some((
                tree.clone(),
                id,
                owner.abs_path(),
                trust(project.read(cx), id, cx),
            ))
        })
        .collect::<Vec<_>>();
    if roots.is_empty() {
        return Task::ready(Ok(true));
    }
    let include = Arc::new(include);
    let project = project.clone();
    cx.spawn(async move |cx| {
        let mut complete = true;
        for (tree, id, root, version) in roots {
            let version = version.context(changed)?;
            let allowed = |owner: &Project, cx: &App| {
                owner.is_local()
                    && !owner.is_shared()
                    && !owner.is_disconnected(cx)
                    && owner.worktree_for_id(id, cx).as_ref() == Some(&tree)
                    && tree.read(cx).abs_path() == root
                    && trust(owner, id, cx) == Some(version)
            };
            let initial = tree.read_with(cx, |tree, _| {
                tree.as_local().map(|local| local.scan_complete())
            });
            initial.context(changed)?.await;
            let mut visited = HashSet::default();
            loop {
                let scope = project.read_with(cx, |owner, cx| {
                    ensure!(allowed(owner, cx), "{changed}");
                    let files = tree.read(cx).snapshot();
                    if files.deferred_scan_dir_count() == 0 {
                        return anyhow::Ok(None);
                    }
                    let visible = captured_source_scope(owner, id, true, cx).context(changed)?;
                    Ok(Some((files, visible)))
                })?;
                let Some((files, visible)) = scope else { break };
                let candidates = cx
                    .background_spawn({
                        let include = include.clone();
                        let root = root.clone();
                        async move {
                            files
                                .entries(false, 0)
                                .filter(|entry| entry.kind.is_unloaded() && !entry.path.is_empty())
                                .filter(|entry| {
                                    visible(&ProjectPath {
                                        worktree_id: id,
                                        path: entry.path.clone(),
                                    }) && include(id, root.as_ref(), &entry.path)
                                })
                                .cloned()
                                .collect::<Vec<_>>()
                        }
                    })
                    .await;
                if candidates.is_empty() {
                    break;
                }
                let mut paths = Vec::new();
                for entry in candidates {
                    if visited.insert(entry.id) {
                        paths.push(entry);
                    } else {
                        complete = false;
                    }
                }
                if paths.is_empty() {
                    break;
                }
                // Bound work on the foreground thread without truncating the
                // requested directory set. Each batch rechecks live visibility.
                for paths in paths.chunks(128) {
                    let mut request = project.read_with(cx, |owner, cx| {
                        ensure!(allowed(owner, cx), "{changed}");
                        let visible =
                            captured_source_scope(owner, id, true, cx).context(changed)?;
                        let tree = tree.read(cx);
                        for entry in paths {
                            ensure!(
                                tree.entry_for_id(entry.id) == Some(entry)
                                    && visible(&ProjectPath {
                                        worktree_id: id,
                                        path: entry.path.clone()
                                    }),
                                "{changed}"
                            );
                        }
                        let paths = paths.iter().map(|entry| entry.path.clone()).collect();
                        anyhow::Ok(
                            tree.as_local()
                                .context(changed)?
                                .refresh_entries_for_paths(paths),
                        )
                    })?;
                    request.next().await;
                }
            }
        }
        Ok(complete)
    })
}

fn visible_source_prefix(
    store: &Entity<crate::worktree_store::WorktreeStore>,
    path: &ProjectPath,
    known: &RelPath,
    writable: bool,
    cx: &App,
) -> bool {
    use settings::Settings as _;
    let Some(handle) = store.read(cx).worktree_for_id(path.worktree_id, cx) else {
        return false;
    };
    let tree = handle.read(cx);
    let absolute = tree.absolutize(&path.path);
    if TrustedWorktrees::has_restricted_worktrees(store, cx)
        || !tree.is_visible()
        || tree.is_path_ignored(&path.path)
        || path.path.as_unix_str().chars().any(char::is_control)
        || store.read(cx).worktrees().any(|other| {
            let other = other.read(cx);
            other.id() != path.worktree_id
                && other.abs_path().starts_with(tree.abs_path().as_ref())
                && absolute.starts_with(other.abs_path().as_ref())
        })
    {
        return false;
    }
    let visible = |settings: &crate::WorktreeSettings| {
        visible_source_settings(settings, &path.path, writable)
    };
    visible(crate::WorktreeSettings::get_global(cx))
        && known.ancestors().all(|ancestor| {
            visible(crate::WorktreeSettings::get(
                Some(settings::SettingsLocation {
                    worktree_id: path.worktree_id,
                    path: ancestor,
                }),
                cx,
            )) && tree
                .entry_for_path(ancestor)
                .is_some_and(visible_source_entry)
        })
}

fn eligible(entry: &Entry, include_ignored: bool) -> bool {
    entry.is_file()
        && !entry.is_fifo
        && !entry.is_external
        && !entry.is_private
        && entry.canonical_path.is_none()
        && (include_ignored || !entry.is_ignored || entry.is_always_included)
        && entry.size <= MAX_SOURCE_BYTES
}

// A filename is only a scheduling hint. Even a file with no resemblance
// to the query still gets indexed, and only parsed declarations become hits.
fn prioritized(inputs: Vec<Input>, priority: Arc<Mutex<String>>) -> impl Iterator<Item = Input> {
    let mut pending = std::collections::VecDeque::from(inputs);
    let mut current = String::new();
    let mut until_refresh = 0;
    std::iter::from_fn(move || {
        if until_refresh == 0 {
            until_refresh = 32;
            let requested = priority.lock().clone();
            if requested != current && !requested.is_empty() {
                current = requested;
                let (owner, leaf) = SymbolQuery::parts(&current);
                let name = if owner.is_empty() {
                    leaf
                } else {
                    SymbolQuery::parts(owner).1
                };
                pending.make_contiguous().sort_by_cached_key(|input| {
                    let stem = input
                        .path
                        .path
                        .file_stem()
                        .unwrap_or_default()
                        .to_lowercase();
                    let short: String = stem
                        .split(['_', '-'])
                        .filter_map(|word| word.chars().next())
                        .collect();
                    let flat = stem.replace(['_', '-'], "");
                    if !flat.is_empty() && name == flat {
                        0
                    } else if !flat.is_empty() && name.starts_with(&flat) {
                        1
                    } else if short.len() > 1 && name.starts_with(&short) {
                        2
                    } else if flat.starts_with(name) {
                        3
                    } else {
                        4
                    }
                });
            }
        }
        until_refresh -= 1;
        pending.pop_front()
    })
}

// IO and parsing finish in arbitrary order. Keep batch membership independent
// of timing so a slow file can hold up its own segment but no others. Every
// incomplete batch has at least one in-flight job, bounding the staging space.
struct SegmentBatches<T> {
    total: usize,
    initial: bool,
    interactive: bool,
    pending: std::collections::BTreeMap<usize, Vec<(usize, T)>>,
}

impl<T> SegmentBatches<T> {
    fn new(total: usize, initial: bool, interactive: bool) -> Self {
        Self {
            total,
            initial,
            interactive,
            pending: Default::default(),
        }
    }

    fn finish(&mut self, ordinal: usize, item: T) -> Option<impl Iterator<Item = T> + use<T>> {
        let head = if self.initial { 16 } else { 0 };
        let (start, width) = if ordinal < head {
            let width = if self.interactive { 8 } else { head };
            (ordinal / width * width, width)
        } else {
            (
                head + (ordinal - head) / FILES_PER_SEGMENT * FILES_PER_SEGMENT,
                FILES_PER_SEGMENT,
            )
        };
        let length = width.min(self.total.checked_sub(start)?);
        let entries = self
            .pending
            .entry(start)
            .or_insert_with(|| Vec::with_capacity(length));
        entries.push((ordinal, item));
        if entries.len() != length {
            return None;
        }
        let mut ready = self.pending.remove(&start)?;
        ready.sort_unstable_by_key(|(position, _)| *position);
        Some(ready.into_iter().map(|(_, value)| value))
    }
}

enum Origin {
    Parsed,
    Reused,
}

impl Source {
    async fn build(
        self,
        executor: BackgroundExecutor,
        sender: async_channel::Sender<(Option<Arc<Segment>>, IndexProgress)>,
    ) {
        let mut progress = IndexProgress {
            building: true,
            ..Default::default()
        };
        let mut languages: HashMap<LanguageId, Option<Arc<Language>>> = HashMap::default();
        let root = self.root;
        let entries: Box<dyn Iterator<Item = &Entry> + Send + '_> = if self.files_only {
            Box::new(
                self.previous
                    .invalid
                    .iter()
                    .filter_map(|path| root.entry_for_path(&path.path)),
            )
        } else {
            Box::new(root.files(self.include_ignored, 0))
        };
        let mut inputs = Vec::new();
        // Adjacent siblings share the ancestor chain of this immutable
        // worktree snapshot. Never reuse the file's own flags or glob rules.
        let mut previous_directory = None;
        for entry in entries {
            if sender.is_closed() {
                return;
            }
            if !eligible(entry, self.include_ignored) {
                continue;
            }
            let parent = entry.path.parent();
            let allowed = match previous_directory {
                Some((previous, allowed)) if previous == parent => allowed,
                _ => {
                    let allowed = permitted_ancestors(&root, &entry.path);
                    previous_directory = Some((parent, allowed));
                    allowed
                }
            };
            if !allowed
                || self.policies.iter().any(|(scope, policy)| {
                    entry.path.starts_with(scope)
                        && (policy.is_path_private(&entry.path)
                            || policy.is_path_excluded(&entry.path))
                })
            {
                continue;
            }
            let path = entry.path.as_std_path();
            let id = self.registry.language_for_file_path(path);
            let language = if let Some(id) = id {
                if let std::collections::hash_map::Entry::Vacant(slot) = languages.entry(id) {
                    let language = match self.registry.load_language(id).await {
                        Ok(Ok(language)) => Some(language),
                        Ok(Err(error)) => {
                            log::warn!("Symbol index could not load grammar: {error}");
                            None
                        }
                        Err(_) => None,
                    };
                    slot.insert(language);
                }
                languages.get(&id).cloned().flatten()
            } else {
                None
            };
            if !language::supports_declarations(language.as_deref(), path) {
                continue;
            }
            inputs.push(Input {
                path: ProjectPath {
                    worktree_id: root.id(),
                    path: entry.path.clone(),
                },
                revision: Revision {
                    id: entry.id,
                    inode: entry.inode,
                    mtime: entry.mtime,
                    size: entry.size,
                    language: id,
                    cacheable: id.is_none_or(|id| self.registry.is_native_language(id)),
                },
                ignored: entry.is_ignored && !entry.is_always_included,
                language,
            });
        }
        progress.total += inputs.len();
        let previous = if self.files_only {
            HashMap::default()
        } else {
            self.previous
                .segments
                .iter()
                .flat_map(|segment| segment.files.iter())
                .map(|file| (file.path.clone(), file.clone()))
                .collect()
        };
        let concurrent = executor.num_cpus().saturating_sub(1).clamp(1, 6);
        if sender.is_closed() {
            return;
        }
        let Ok(canonical_root) = self.fs.canonicalize(root.abs_path()).await else {
            progress.skipped = inputs.len().max(1);
            progress.building = false;
            if sender.send((None, progress)).await.is_err() {
                log::trace!("Symbol consumer closed");
            }
            return;
        };
        let loading = self.load_cache && !self.files_only && previous.is_empty();
        let mut persisted = if loading && let Some(lease) = &self.cache_write {
            lease.load()
        } else {
            HashMap::default()
        };
        let mut live = Vec::new();
        let mut repairs = cache::Repairs::default();
        let mut reusable = Vec::new();
        if !self.previous.segments.is_empty() {
            // Watchers can report a save as a removal followed by an addition.
            // Even when that forces fresh enumeration, unchanged posting lists
            // can be shared if every member is still eligible in this snapshot.
            let candidates = if self.files_only {
                None
            } else {
                Some(
                    inputs
                        .iter()
                        .map(|input| (&input.path, input))
                        .collect::<HashMap<_, _>>(),
                )
            };
            let mut retained = HashSet::default();
            for segment in &self.previous.segments {
                let clean = segment.files.len() == FILES_PER_SEGMENT
                    && segment.files.iter().all(|file| {
                        !self.previous.invalid.contains(&file.path)
                            && candidates.as_ref().is_none_or(|candidates| {
                                candidates.get(&file.path).is_some_and(|input| {
                                    file.revision == input.revision && file.ignored == input.ignored
                                })
                            })
                    });
                if !clean {
                    if self.files_only {
                        reusable.extend(
                            segment
                                .files
                                .iter()
                                .filter(|file| !self.previous.invalid.contains(&file.path))
                                .cloned(),
                        );
                    }
                    continue;
                }
                if self.files_only {
                    progress.total += segment.files.len();
                } else {
                    retained.extend(segment.files.iter().map(|file| file.path.clone()));
                }
                progress.reused += segment.files.len();
                progress.declarations += segment
                    .files
                    .iter()
                    .map(|file| file.data.records.len())
                    .sum::<usize>();
                if self.cache_write.is_some() {
                    live.extend(
                        segment
                            .files
                            .iter()
                            .filter(|file| file.revision.cacheable && !file.ignored)
                            .cloned(),
                    );
                }
                if sender
                    .send((Some(segment.clone()), progress))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            progress.total += reusable.len();
            if !retained.is_empty() {
                inputs.retain(|input| !retained.contains(&input.path));
            }
        }
        let mut batches = SegmentBatches::new(
            inputs.len() + reusable.len(),
            progress.reused == 0,
            !self.priority.lock().is_empty(),
        );
        let jobs = stream::iter(prioritized(inputs, self.priority.clone()))
            .map(|input| {
                let existing = previous
                    .get(&input.path)
                    .filter(|entry| {
                        !self.previous.invalid.contains(&input.path)
                            && entry.revision == input.revision
                            && entry.ignored == input.ignored
                    })
                    .cloned();
                if let Some(file) = existing {
                    return Task::ready(Ok((file, Origin::Reused)));
                }
                let cached = if input.revision.cacheable && !input.ignored {
                    persisted.remove(input.path.path.as_unix_str())
                } else {
                    None
                };
                let fs = self.fs.clone();
                let path = canonical_root.join(input.path.path.as_std_path());
                let permits = self.permits.clone();
                executor.spawn_with_priority(Priority::Low, async move {
                    index_file(fs, path, input, cached, permits).await
                })
            })
            .chain(stream::iter(
                reusable
                    .into_iter()
                    .map(|file| Task::ready(Ok((file, Origin::Reused)))),
            ))
            .enumerate()
            .map(|(ordinal, task)| async move { (ordinal, task.await) })
            .buffer_unordered(concurrent);
        futures::pin_mut!(jobs);
        while let Some((ordinal, result)) = jobs.next().await {
            if sender.is_closed() {
                return;
            }
            let Some(ready) = batches.finish(ordinal, result) else {
                continue;
            };
            let mut files = Vec::with_capacity(ready.size_hint().0);
            for result in ready {
                match result {
                    Ok((file, origin)) => {
                        match origin {
                            Origin::Parsed => {
                                progress.parsed += 1;
                                if (loading || !self.load_cache)
                                    && file.revision.cacheable
                                    && !file.ignored
                                    && self.cache_write.is_some()
                                {
                                    repairs.mark(file.path.path.as_unix_str());
                                }
                            }
                            Origin::Reused => progress.reused += 1,
                        }
                        progress.declarations += file.data.records.len();
                        if file.revision.cacheable && !file.ignored && self.cache_write.is_some() {
                            live.push(file.clone());
                        }
                        files.push(file);
                    }
                    Err(_) => progress.skipped += 1,
                }
            }
            if files.is_empty() {
                continue;
            }
            let segment = Arc::new(Segment::new(root.id(), files));
            if sender.send((Some(segment), progress)).await.is_err() {
                return;
            }
        }
        if let Some(lease) = self.cache_write
            && !sender.is_closed()
            && let Err(error) = lease.save(&live, &repairs)
        {
            log::warn!("Could not save the local symbol cache: {error}");
        }
        progress.building = false;
        if sender.send((None, progress)).await.is_err() {
            log::trace!("Symbol index consumer closed");
        }
    }
}

// Visiting ordered declaration names once also bounds work for minified
// files with thousands of declarations on the same line.
fn source_coordinates(source: &str) -> impl FnMut(usize) -> Option<(u32, u32)> + '_ {
    let (mut offset, mut row, mut column) = (0, 0, 0);
    move |target| {
        let span = source.get(offset..target)?;
        let tail = if let Some((lines, tail)) = span.rsplit_once('\n') {
            row += lines.matches('\n').count() as u32 + 1;
            column = 0;
            tail
        } else {
            span
        };
        column += tail.encode_utf16().count() as u32;
        offset = target;
        Some((row, column))
    }
}

async fn index_file(
    fs: Arc<dyn Fs>,
    absolute: PathBuf,
    input: Input,
    cached: Option<cache::StoredFile>,
    permits: Arc<Semaphore>,
) -> anyhow::Result<(Arc<IndexedFile>, Origin)> {
    let language_name = input
        .language
        .as_ref()
        .map(|language| language.name().to_string())
        .unwrap_or_default();
    anyhow::ensure!(
        fs.canonicalize(&absolute).await? == absolute,
        "source path changed"
    );
    let bytes = fs.load_bytes(&absolute).await?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_SOURCE_BYTES,
        "source file changed size"
    );
    let mut source = match std::str::from_utf8(&bytes) {
        Ok(text) if !text.contains('\0') => {
            text.strip_prefix('\u{feff}').unwrap_or(text).to_owned()
        }
        _ => worktree::decode_file_text_to_rope(fs.as_ref(), &absolute)
            .await?
            .0
            .to_string(),
    };
    // I/O is bounded per root by buffer_unordered. A slow filesystem must
    // not own the project's shared parser slots while another root is ready.
    let _permit = permits.acquire_arc().await;
    let digest = cache::digest(&bytes);
    language::LineEnding::normalize(&mut source);
    let mut cached_coordinates = source_coordinates(&source);
    let (data, origin) = if let Some(cached) = cached.and_then(cache::StoredFile::decode)
        && cached.digest == digest
        && cached.language == language_name
        && u32::try_from(cached.records.len()).is_ok()
        && cached.records.iter().all(|record| {
            SymbolKind::from_proto(record.kind) != SymbolKind::Null
                && !record.name.is_empty()
                && cached.containers.get(record.container as usize).is_some()
                && cached_coordinates(record.range.start as usize)
                    == Some((record.row, record.column))
                && record
                    .item_rows
                    .range(record.row)
                    .is_some_and(|rows| *rows.end() as usize <= source.len())
                && source.get(record.offsets()) == Some(record.name.as_str())
                && record.signature
                    == names::signature(
                        &source,
                        &record.offsets(),
                        SymbolKind::from_proto(record.kind),
                    )
        }) {
        (cached, Origin::Reused)
    } else {
        let mut declarations = language::declarations(
            &source,
            input.language.as_deref(),
            input.path.path.as_std_path(),
        )?;
        declarations.sort_by_key(|declaration| declaration.range.start);
        // A file is an independently reusable cache block. Intern containers
        // here so edits never invalidate another file's string indices.
        let mut containers = collections::IndexSet::<SharedString>::default();
        let mut records = Vec::with_capacity(declarations.len());
        let mut coordinates = source_coordinates(&source);
        // Nested declarations finish out of order. Resolve both ends
        // without scanning each enclosing type's body again.
        u32::try_from(source.len())?;
        let line_ends = std::cell::OnceCell::new();
        for declaration in declarations {
            let Some((row, column)) = coordinates(declaration.range.start) else {
                continue;
            };
            let item_rows = declaration
                .item_range
                .as_ref()
                .filter(|item| {
                    item.start <= declaration.range.start
                        && declaration.range.end <= item.end
                        && item.end <= source.len()
                })
                .and_then(|item| {
                    let line_ends = line_ends.get_or_init(|| {
                        source
                            .match_indices('\n')
                            .map(|(offset, _)| offset as u32)
                            .collect::<Vec<_>>()
                    });
                    let at = |position| {
                        u32::try_from(
                            line_ends.partition_point(|offset| (*offset as usize) < position),
                        )
                        .ok()
                    };
                    let first = at(item.start)?;
                    let last = at(item.end.checked_sub(1)?)?;
                    ItemRows::new(first, row, last)
                })
                .unwrap_or(ItemRows::MISSING);
            let (slot, _) = containers.insert_full(declaration.container.into());
            let container = u32::try_from(slot)?;
            records.push(Record {
                name: declaration.name.into(),
                container,
                kind: declaration.kind.to_proto(),
                signature: names::signature(&source, &declaration.range, declaration.kind),
                range: u32::try_from(declaration.range.start)?
                    ..u32::try_from(declaration.range.end)?,
                row,
                item_rows,
                column,
            });
        }
        (
            Arc::new(FileSymbols {
                digest,
                language: language_name,
                containers: containers.into_iter().collect(),
                records: records.into_boxed_slice(),
            }),
            Origin::Parsed,
        )
    };
    let parsed_language = input
        .language
        .as_ref()
        .filter(|language| {
            matches!(origin, Origin::Parsed)
                && language
                    .grammar()
                    .is_some_and(|grammar| grammar.outline_config.is_some())
                && source.as_bytes() == bytes.as_slice()
        })
        .map(Arc::downgrade);
    Ok((
        Arc::new(IndexedFile {
            parsed_language,
            path: input.path,
            revision: input.revision,
            ignored: input.ignored,
            data,
        }),
        origin,
    ))
}

#[cfg(test)]
mod tests;
