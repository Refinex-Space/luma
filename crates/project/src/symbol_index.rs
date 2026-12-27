mod cache;
mod names;

use names::Segment;
pub use names::{IndexedSymbol, SymbolMatch, SymbolQuery, signature};

use crate::{
    Entry, Event, Project, ProjectEntryId, ProjectPath, WorktreeId,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use collections::{HashMap, HashSet};
use fs::{Fs, MTime};
use futures::{StreamExt, stream};
use gpui::{App, AppContext, BackgroundExecutor, Context, Entity, Priority, Task};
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
    name: String,
    container: String,
    kind: i32,
    range: Range<usize>,
    row: u32,
    column: u32,
    signature: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileSymbols {
    digest: String,
    language: String,
    records: Vec<Record>,
}

struct IndexedFile {
    path: ProjectPath,
    revision: Revision,
    ignored: bool,
    data: Arc<FileSymbols>,
}

#[derive(Clone, Default)]
pub struct SymbolSnapshot {
    segments: Vec<Arc<Segment>>,
    invalid: Arc<HashSet<ProjectPath>>,
}

impl SymbolSnapshot {
    pub fn search(&self, query: SymbolQuery<'_>, cancelled: &AtomicBool) -> Vec<SymbolMatch> {
        names::search(self, query, cancelled)
    }
}

pub struct SymbolIndex {
    project: Entity<Project>,
    snapshot: SymbolSnapshot,
    progress: IndexProgress,
    generation: usize,
    cache_lease: Arc<AtomicBool>,
    load_cache: bool,
    scan: Option<Task<()>>,
    language_watch: Option<Task<()>>,
    priority: Arc<Mutex<String>>,
    include_ignored: bool,
    cache_directory: Option<PathBuf>,
}

impl SymbolIndex {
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
            generation: 0,
            cache_lease: Arc::default(),
            load_cache: true,
            scan: None,
            language_watch: None,
            priority: Arc::default(),
            include_ignored: false,
            cache_directory,
        };
        if !project.read(cx).is_local() {
            return index;
        }

        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |index, _, event, cx| {
                let (TrustedWorktreesEvent::Restricted(changed, _)
                | TrustedWorktreesEvent::Trusted(changed, _)) = event;
                if *changed == store {
                    index.schedule(cx);
                }
            })
            .detach();
        }
        cx.subscribe(&project, |index, _, event, cx| {
            match event {
                Event::WorktreeUpdatedEntries(root, changes) => {
                    let invalid = Arc::make_mut(&mut index.snapshot.invalid);
                    for (path, _, _) in changes.iter() {
                        invalid.insert(ProjectPath {
                            worktree_id: *root,
                            path: path.clone(),
                        });
                    }
                }
                Event::WorktreeRemoved(root) => {
                    index
                        .snapshot
                        .segments
                        .retain(|segment| segment.root != *root);
                    Arc::make_mut(&mut index.snapshot.invalid)
                        .retain(|path| path.worktree_id != *root);
                }
                Event::WorktreeAdded(_) | Event::WorktreePathsChanged { .. } => {}
                _ => return,
            }
            index.schedule(cx);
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
        }
    }

    pub fn progress(&self) -> IndexProgress {
        self.progress
    }
    pub fn snapshot(&self) -> SymbolSnapshot {
        self.snapshot.clone()
    }

    pub fn include_ignored(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.include_ignored != enabled && self.project.read(cx).is_local() {
            self.include_ignored = enabled;
            self.schedule(cx);
        }
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.cache_lease.store(false, Ordering::Release);
        self.cache_lease = Arc::new(AtomicBool::new(true));
        let generation = self.generation;
        self.progress.building = true;
        cx.notify();
        self.scan = Some(cx.spawn(async move |index, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let Ok(roots) = index.read_with(cx, |this, cx| {
                this.project
                    .read(cx)
                    .visible_worktrees(cx)
                    .filter(|tree| tree.read(cx).is_local())
                    .collect::<Vec<_>>()
            }) else {
                return;
            };
            for root in &roots {
                let ready = root.read_with(cx, |tree, _| {
                    tree.as_local().map(|local| local.scan_complete())
                });
                if let Some(ready) = ready {
                    ready.await;
                }
            }

            let Ok(Some(source)) = index.read_with(cx, |this, cx| {
                if generation != this.generation {
                    return None;
                }
                let project = this.project.read(cx);
                let restricted =
                    TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx);
                let cache_directory = if restricted {
                    None
                } else {
                    this.cache_directory.clone()
                };
                Some(Source {
                    priority: this.priority.clone(),
                    cache_lease: this.cache_lease.clone(),
                    load_cache: this.load_cache,
                    roots: roots.iter().map(|root| root.read(cx).snapshot()).collect(),
                    fs: project.fs().clone(),
                    registry: project.languages().clone(),
                    previous: this.snapshot.clone(),
                    include_ignored: this.include_ignored,
                    cache_directory,
                })
            }) else {
                return;
            };
            let executor = cx.background_executor().clone();
            let (sender, receiver) = async_channel::bounded(2);
            let task = cx.background_spawn(async move { source.build(executor, sender).await });
            let mut next = SymbolSnapshot::default();
            let incremental = index
                .read_with(cx, |index, _| !index.snapshot.segments.is_empty())
                .unwrap_or(false);
            while let Ok((segment, progress)) = receiver.recv().await {
                if let Some(segment) = segment {
                    next.segments.push(segment);
                }
                // Do not make unchanged declarations disappear while regenerating
                // other shards. The first load can publish immediately.
                if incremental && progress.building {
                    continue;
                }
                let Ok(true) = index.update(cx, |this, cx| {
                    if generation != this.generation {
                        return false;
                    }
                    this.snapshot = next.clone();
                    this.progress = progress;
                    if !progress.building {
                        this.load_cache = true;
                    }
                    cx.notify();
                    true
                }) else {
                    return;
                };
            }
            task.await;
        }));
    }
}

impl Drop for SymbolIndex {
    fn drop(&mut self) {
        self.cache_lease.store(false, Ordering::Release);
    }
}

struct Source {
    priority: Arc<Mutex<String>>,
    cache_lease: Arc<AtomicBool>,
    load_cache: bool,
    roots: Vec<worktree::Snapshot>,
    fs: Arc<dyn Fs>,
    registry: Arc<LanguageRegistry>,
    previous: SymbolSnapshot,
    include_ignored: bool,
    cache_directory: Option<PathBuf>,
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
    if !tree.is_visible() || !permitted_ancestors(&tree.snapshot(), &path.path) {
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
        let mut trees = Vec::new();
        for root in self.roots {
            let mut inputs = Vec::new();
            for entry in root.files(self.include_ignored, 0) {
                if !eligible(entry, self.include_ignored)
                    || !permitted_ancestors(&root, &entry.path)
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
            trees.push((root, inputs));
        }

        let previous = self
            .previous
            .segments
            .iter()
            .flat_map(|segment| segment.files.iter())
            .map(|file| (file.path.clone(), file.clone()))
            .collect::<HashMap<_, _>>();
        let concurrent = executor.num_cpus().saturating_sub(1).clamp(1, 6);
        for (root, inputs) in trees {
            if sender.is_closed() {
                return;
            }
            let cache_path = self
                .cache_directory
                .as_ref()
                .map(|base| cache::path(base, root.abs_path()));
            let Ok(canonical_root) = self.fs.canonicalize(root.abs_path()).await else {
                progress.skipped += inputs.len();
                continue;
            };
            let mut persisted = if self.load_cache && previous.is_empty() {
                cache_path.as_deref().map(cache::load).unwrap_or_default()
            } else {
                HashMap::default()
            };
            let mut live = Vec::new();
            let previous_count = if previous.is_empty() {
                persisted.len()
            } else {
                self.previous
                    .segments
                    .iter()
                    .filter(|segment| segment.root == root.id())
                    .flat_map(|segment| segment.files.iter())
                    .filter(|file| !file.ignored)
                    .count()
            };
            let mut changed = previous_count != inputs.iter().filter(|file| !file.ignored).count();
            let mut jobs = stream::iter(prioritized(inputs, self.priority.clone()))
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
                    executor.spawn_with_priority(Priority::Low, async move {
                        index_file(fs, path, input, cached).await
                    })
                })
                .buffered(concurrent);
            loop {
                let batch_size = if progress.parsed + progress.reused == 0 {
                    16
                } else {
                    FILES_PER_SEGMENT
                };
                let mut files = Vec::with_capacity(batch_size);
                while files.len() < batch_size {
                    let Some(result) = jobs.next().await else {
                        break;
                    };
                    if sender.is_closed() {
                        return;
                    }
                    match result {
                        Ok((file, origin)) => {
                            match origin {
                                Origin::Parsed => {
                                    progress.parsed += 1;
                                    changed |= !file.ignored;
                                }
                                Origin::Reused => progress.reused += 1,
                            }
                            progress.declarations += file.data.records.len();
                            if file.revision.cacheable && !file.ignored && cache_path.is_some() {
                                live.push(file.clone());
                            }
                            files.push(file);
                        }
                        Err(_) => progress.skipped += 1,
                    }
                }
                if files.is_empty() {
                    break;
                }
                let segment = Arc::new(Segment::new(root.id(), files));
                if sender.send((Some(segment), progress)).await.is_err() {
                    return;
                }
            }
            if changed
                && let Some(path) = cache_path
                && !sender.is_closed()
                && self.cache_lease.load(Ordering::Acquire)
                && let Err(error) = cache::save(&path, &live, &self.cache_lease)
            {
                log::warn!("Could not save the local symbol cache: {error}");
            }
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
    cached: Option<Arc<FileSymbols>>,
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
    let digest = cache::digest(&bytes);
    let mut source = match std::str::from_utf8(&bytes) {
        Ok(text) if !text.contains('\0') => {
            text.strip_prefix('\u{feff}').unwrap_or(text).to_owned()
        }
        _ => worktree::decode_file_text_to_rope(fs.as_ref(), &absolute)
            .await?
            .0
            .to_string(),
    };
    language::LineEnding::normalize(&mut source);
    let mut cached_coordinates = source_coordinates(&source);
    let (data, origin) = if let Some(cached) = cached
        && cached.digest == digest
        && cached.language == language_name
        && cached.records.iter().all(|record| {
            SymbolKind::from_proto(record.kind) != SymbolKind::Null
                && !record.name.is_empty()
                && cached_coordinates(record.range.start) == Some((record.row, record.column))
                && source.get(record.range.clone()) == Some(record.name.as_str())
                && record.signature
                    == names::signature(&source, &record.range, SymbolKind::from_proto(record.kind))
        }) {
        (cached, Origin::Reused)
    } else {
        let mut declarations = language::declarations(
            &source,
            input.language.as_deref(),
            input.path.path.as_std_path(),
        )?;
        declarations.sort_by_key(|declaration| declaration.range.start);
        let mut records = Vec::with_capacity(declarations.len());
        let mut coordinates = source_coordinates(&source);
        for declaration in declarations {
            let Some((row, column)) = coordinates(declaration.range.start) else {
                continue;
            };
            records.push(Record {
                name: declaration.name,
                container: declaration.container,
                kind: declaration.kind.to_proto(),
                signature: names::signature(&source, &declaration.range, declaration.kind),
                range: declaration.range,
                row,
                column,
            });
        }
        (
            Arc::new(FileSymbols {
                digest,
                language: language_name,
                records,
            }),
            Origin::Parsed,
        )
    };
    Ok((
        Arc::new(IndexedFile {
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
