use std::{
    cell::LazyCell,
    collections::BTreeSet,
    io::{Cursor, ErrorKind, Read},
    ops::Range,
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use async_channel::{Receiver, Sender, bounded, unbounded};
use collections::HashMap;
use fs::{Fs, ReadSeek};
use futures::FutureExt as _;
use futures::{SinkExt, StreamExt, select_biased, stream::FuturesOrdered};
use gpui::{App, AppContext, AsyncApp, BackgroundExecutor, Entity, Priority, Task};
use language::{Buffer, BufferSnapshot, Point};
use parking_lot::Mutex;
use postage::oneshot;
use rpc::{AnyProtoClient, proto};
use text::Rope;

use encoding_rs::Encoding;
use file_content::{
    ByteContent, DecodingReader, FILE_ANALYSIS_BYTES, decode_byte_header, detect_encoding,
};
use util::{ResultExt, maybe, rel_path::RelPath};
use worktree::{Entry, ProjectEntryId, Snapshot, Worktree, WorktreeSettings};

use crate::{
    Project, ProjectItem, ProjectPath, RemotelyCreatedModels,
    buffer_store::BufferStore,
    search::{MatchPositionHint, SearchQuery, SearchResult},
    worktree_store::WorktreeStore,
};

pub struct Search {
    buffer_store: Entity<BufferStore>,
    worktree_store: Entity<WorktreeStore>,
    limit: usize,
    kind: SearchKind,
}

/// Represents search setup, before it is actually kicked off with Search::into_results
enum SearchKind {
    /// Search for candidates by inspecting file contents on file system, avoiding loading the buffer unless we know that a given file contains a match.
    Local {
        fs: Arc<dyn Fs>,
        worktrees: Vec<Entity<Worktree>>,
        text_only: bool,
    },
    /// Query remote host for candidates. As of writing, the host runs a local search in "buffers with matches only" mode.
    Remote {
        client: AnyProtoClient,
        remote_id: u64,
        models: Arc<Mutex<RemotelyCreatedModels>>,
    },
    /// Run search against a known set of candidates. Even when working with a remote host, this won't round-trip to host.
    OpenBuffersOnly,
}

/// Represents results of project search and allows one to either obtain match positions OR
/// just the handles to buffers that may match the search. Grabbing the handles is cheaper than obtaining full match positions, because in that case we'll look for
/// at most one match in each file.
#[must_use]
pub struct SearchResultsHandle {
    results: Receiver<SearchResult>,
    matching_buffers: Receiver<(Entity<Buffer>, MatchPositionHint)>,
    trigger_search: Box<dyn FnOnce(&mut App) -> Task<()> + Send + Sync>,
    progress: Arc<SearchProgress>,
}

pub struct SearchResults<T> {
    pub task_handle: Task<()>,
    pub rx: Receiver<T>,
    progress: Arc<SearchProgress>,
}

#[derive(Default)]
struct SearchProgress {
    finished: AtomicBool,
    failed: AtomicBool,
    limit_reached: AtomicBool,
}

impl SearchProgress {
    fn limit_candidates<T>(&self, candidates: &mut Vec<T>, remaining: &mut usize) {
        if candidates.len() > *remaining {
            candidates.truncate(*remaining);
            self.limit_reached.store(true, Ordering::Relaxed);
        }
        *remaining -= candidates.len();
    }

    fn record_result(&self, result: anyhow::Result<()>) {
        // Reaching a limit also closes outstanding workers' reply channels.
        if result.is_err() && !self.limit_reached.load(Ordering::Relaxed) {
            self.failed.store(true, Ordering::Relaxed);
            result.log_err();
        }
    }
}

impl<T> SearchResults<T> {
    /// Drain the receiver before relying on the results for a bulk edit.
    /// A closed channel alone does not distinguish success from cancellation.
    pub fn incomplete(&self) -> bool {
        !self.progress.finished.load(Ordering::Acquire)
            || self.progress.failed.load(Ordering::Relaxed)
            || self.progress.limit_reached.load(Ordering::Relaxed)
            || !self.rx.is_empty()
    }
}

impl SearchResultsHandle {
    pub fn results(self, cx: &mut App) -> SearchResults<SearchResult> {
        SearchResults {
            task_handle: (self.trigger_search)(cx),
            rx: self.results,
            progress: self.progress,
        }
    }
    pub fn matching_buffers(
        self,
        cx: &mut App,
    ) -> SearchResults<(Entity<Buffer>, MatchPositionHint)> {
        SearchResults {
            task_handle: (self.trigger_search)(cx),
            rx: self.matching_buffers,
            progress: self.progress,
        }
    }
}

#[derive(Clone)]
enum FindSearchCandidates {
    Local {
        fs: Arc<dyn Fs>,
        /// Start off with all paths in project and filter them based on:
        /// - Include filters
        /// - Exclude filters
        /// - Only open buffers
        /// - Scan ignored files
        /// Put another way: filter out files that can't match (without looking at file contents)
        input_paths_rx: Receiver<InputPath>,
        /// After that, if the buffer is not yet loaded, we'll figure out if it contains at least one match
        /// based on disk contents of a buffer. This step is not performed for buffers we already have in memory.
        confirm_contents_will_match_tx: Sender<MatchingEntry>,
        confirm_contents_will_match_rx: Receiver<MatchingEntry>,
    },
    Remote,
    OpenBuffersOnly,
}

impl Search {
    pub fn local(
        fs: Arc<dyn Fs>,
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
        limit: usize,
        cx: &mut App,
    ) -> Self {
        let mut worktrees = worktree_store
            .read(cx)
            .visible_worktrees(cx)
            .collect::<Vec<_>>();
        worktrees.sort_by_key(|worktree| worktree.read(cx).id());
        Self {
            kind: SearchKind::Local {
                fs,
                worktrees,
                text_only: false,
            },
            buffer_store,
            worktree_store,
            limit,
        }
    }

    pub(crate) fn remote(
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
        limit: usize,
        client_state: (AnyProtoClient, u64, Arc<Mutex<RemotelyCreatedModels>>),
    ) -> Self {
        Self {
            kind: SearchKind::Remote {
                client: client_state.0,
                remote_id: client_state.1,
                models: client_state.2,
            },
            buffer_store,
            worktree_store,
            limit,
        }
    }
    pub(crate) fn open_buffers_only(
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
        limit: usize,
    ) -> Self {
        Self {
            kind: SearchKind::OpenBuffersOnly,
            buffer_store,
            worktree_store,
            limit,
        }
    }

    pub(super) fn defer_syntax(&mut self) {
        if let SearchKind::Local { text_only, .. } = &mut self.kind {
            *text_only = true;
        }
    }

    pub const MAX_SEARCH_RESULT_FILES: usize = 5_000;
    pub const MAX_SEARCH_RESULT_RANGES: usize = 10_000;
    /// Prepares a project search run. The resulting [`SearchResultsHandle`] has to be used to specify whether you're interested in matching buffers
    /// or full search results.
    pub fn into_handle(mut self, query: SearchQuery, cx: &mut App) -> SearchResultsHandle {
        let mut open_buffers = HashMap::default();
        let mut unnamed_buffers = Vec::new();
        let mut entryless_file_buffers = Vec::new();
        const MAX_CONCURRENT_BUFFER_OPENS: usize = 64;
        let searches_all_unnamed_buffers = !matches!(self.kind, SearchKind::OpenBuffersOnly);
        let buffers = self.buffer_store.read(cx);
        for handle in buffers.buffers() {
            let buffer = handle.read(cx);
            if let Some(directory) = query.directory()
                && !buffer.file().is_some_and(|file| {
                    file.worktree_id(cx) == directory.worktree_id
                        && file.path().starts_with(&directory.path)
                })
            {
                continue;
            }
            if !buffers.is_searchable(&buffer.remote_id()) {
                continue;
            } else if buffer
                .file()
                .is_some_and(|file| file.disk_state().is_deleted())
            {
                continue;
            } else if let Some(entry_id) = buffer.entry_id(cx) {
                open_buffers.insert(entry_id, buffer.as_rope().clone());
            } else if searches_all_unnamed_buffers {
                match (&self.kind, buffer.file()) {
                    (SearchKind::Local { .. }, Some(file)) => {
                        let sort_key = (file.worktree_id(cx).to_proto(), file.path().clone());
                        entryless_file_buffers.push((sort_key, handle));
                    }
                    (SearchKind::Remote { .. }, _) => {}
                    _ => unnamed_buffers.push(handle),
                }
            };
        }
        unnamed_buffers.sort_by_cached_key(|buffer| path_key_sort_key(buffer, cx));
        entryless_file_buffers.sort_by(|(key_a, _), (key_b, _)| key_a.cmp(key_b));
        let progress = Arc::new(SearchProgress::default());
        progress.limit_candidates(&mut unnamed_buffers, &mut self.limit);
        progress.limit_candidates(&mut entryless_file_buffers, &mut self.limit);
        let open_buffers = Arc::new(open_buffers);
        let executor = cx.background_executor().clone();
        let (tx, rx) = unbounded();
        let (grab_buffer_snapshot_tx, grab_buffer_snapshot_rx) =
            unbounded::<(Entity<Buffer>, MatchPositionHint)>();
        let matching_buffers = grab_buffer_snapshot_rx.clone();
        let results_progress = progress.clone();
        let trigger_search = Box::new(move |cx: &mut App| {
            cx.spawn(async move |cx| {
                // Keep the chosen output stream open until every worker has published its status.
                let should_find_all_matches = !tx.is_closed();
                let _matching_buffers_tx =
                    (!should_find_all_matches).then(|| grab_buffer_snapshot_tx.clone());
                for buffer in unnamed_buffers {
                    if grab_buffer_snapshot_tx
                        .send((buffer, MatchPositionHint::default()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }

                let (find_all_matches_tx, find_all_matches_rx) =
                    bounded(MAX_CONCURRENT_BUFFER_OPENS);
                let query = Arc::new(query);
                let (candidate_searcher, tasks) = match self.kind {
                    SearchKind::OpenBuffersOnly => {
                        let mut open_buffers = cx.update(|cx| self.all_loaded_buffers(&query, cx));
                        progress.limit_candidates(&mut open_buffers, &mut self.limit);
                        let fill_requests = cx
                            .background_spawn(async move {
                                for buffer in open_buffers {
                                    if let Err(_) = grab_buffer_snapshot_tx
                                        .send((buffer, MatchPositionHint::default()))
                                        .await
                                    {
                                        return;
                                    }
                                }
                            })
                            .boxed_local();
                        (FindSearchCandidates::OpenBuffersOnly, vec![fill_requests])
                    }
                    SearchKind::Local {
                        fs,
                        ref mut worktrees,
                        text_only,
                    } => {
                        let (get_buffer_for_full_scan_tx, get_buffer_for_full_scan_rx) =
                            unbounded();
                        let (confirm_contents_will_match_tx, confirm_contents_will_match_rx) =
                            bounded(64);
                        let (sorted_search_results_tx, sorted_search_results_rx) = unbounded();

                        let (input_paths_tx, input_paths_rx) = unbounded();
                        let tasks = vec![
                            cx.spawn(Self::provide_search_paths(
                                std::mem::take(worktrees),
                                query.clone(),
                                input_paths_tx,
                                sorted_search_results_tx,
                                tx.clone(),
                                progress.clone(),
                            ))
                            .boxed_local(),
                            Self::open_buffers(
                                self.buffer_store,
                                text_only,
                                get_buffer_for_full_scan_rx,
                                grab_buffer_snapshot_tx,
                                entryless_file_buffers,
                                progress.clone(),
                                cx.clone(),
                            )
                            .boxed_local(),
                            cx.background_spawn(Self::maintain_sorted_search_results(
                                sorted_search_results_rx,
                                get_buffer_for_full_scan_tx,
                                self.limit,
                                progress.clone(),
                            ))
                            .boxed_local(),
                        ];
                        (
                            FindSearchCandidates::Local {
                                fs,
                                confirm_contents_will_match_tx,
                                confirm_contents_will_match_rx,
                                input_paths_rx,
                            },
                            tasks,
                        )
                    }
                    SearchKind::Remote {
                        client,
                        remote_id,
                        models,
                    } => {
                        // FindSearchCandidatesDone cannot attest that the host read every file.
                        // Only searches of a known set of open buffers are verifiable remotely.
                        progress.failed.store(true, Ordering::Relaxed);
                        let (handle, rx) = self
                            .buffer_store
                            .update(cx, |this, _| this.register_project_search_result_handle());

                        let cancel_ongoing_search = util::defer({
                            let client = client.clone();
                            move || {
                                _ = client.send(proto::FindSearchCandidatesCancelled {
                                    project_id: remote_id,
                                    handle,
                                });
                            }
                        });
                        let request = client.request(proto::FindSearchCandidates {
                            project_id: remote_id,
                            query: Some(query.to_proto()),
                            limit: self.limit as _,
                            handle,
                        });

                        let buffer_store = self.buffer_store;
                        let guard = cx.update(|cx| {
                            Project::retain_remotely_created_models_impl(
                                &models,
                                &buffer_store,
                                &self.worktree_store,
                                cx,
                            )
                        });

                        let issue_remote_buffers_request = cx
                            .spawn(async move |cx| {
                                maybe!(async move {
                                    request.await?;

                                    let (buffer_tx, buffer_rx) = bounded(24);

                                    let wait_for_remote_buffers = cx.spawn(async move |cx| {
                                        while let Ok(buffer_id) = rx.recv().await {
                                            let buffer =
                                                buffer_store.update(cx, |buffer_store, cx| {
                                                    buffer_store
                                                        .wait_for_remote_buffer(buffer_id, cx)
                                                });
                                            buffer_tx.send(buffer).await?;
                                        }
                                        anyhow::Ok(())
                                    });

                                    let forward_buffers = cx.background_spawn(async move {
                                        while let Ok(buffer) = buffer_rx.recv().await {
                                            grab_buffer_snapshot_tx
                                                .send((buffer.await?, MatchPositionHint::default()))
                                                .await?;
                                        }
                                        anyhow::Ok(())
                                    });
                                    futures::future::try_join(
                                        wait_for_remote_buffers,
                                        forward_buffers,
                                    )
                                    .await?;

                                    drop(guard);
                                    cancel_ongoing_search.abort();
                                    anyhow::Ok(())
                                })
                                .await
                                .log_err();
                            })
                            .boxed_local();
                        (
                            FindSearchCandidates::Remote,
                            vec![issue_remote_buffers_request],
                        )
                    }
                };

                let _executor = executor.clone();
                let worker_progress = progress.clone();
                let worker_pool = executor.spawn(async move {
                    let num_cpus = _executor.num_cpus();

                    assert!(num_cpus > 0);
                    _executor
                        .scoped(|scope| {
                            let worker_count = (num_cpus - 1).max(1);
                            for _ in 0..worker_count {
                                let worker = Worker {
                                    query: query.clone(),
                                    open_buffers: open_buffers.clone(),
                                    candidates: candidate_searcher.clone(),
                                    find_all_matches_rx: find_all_matches_rx.clone(),
                                    progress: worker_progress.clone(),
                                };
                                scope.spawn(worker.run());
                            }

                            drop(find_all_matches_rx);
                            drop(candidate_searcher);
                        })
                        .await;
                });

                let (sorted_matches_tx, sorted_matches_rx) = unbounded();
                // The caller of `into_handle` decides whether they're interested in all matches (files that matched + all matching ranges) or
                // just the files. *They are using the same stream as the guts of the project search do*.
                // This means that we cannot grab values off of that stream unless it's strictly needed for making a progress in project search.
                //
                // Grabbing buffer snapshots is only necessary when we're looking for all matches. If the caller decided that they're not interested
                // in all matches, running that task unconditionally would hinder caller's ability to observe all matching file paths.
                let buffer_snapshots = if should_find_all_matches {
                    Some(
                        Self::grab_buffer_snapshots(
                            grab_buffer_snapshot_rx,
                            find_all_matches_tx,
                            sorted_matches_tx,
                            progress.clone(),
                            cx.clone(),
                        )
                        .boxed_local(),
                    )
                } else {
                    drop(find_all_matches_tx);
                    None
                };
                let ensure_matches_are_reported_in_order = if should_find_all_matches {
                    Some(
                        Self::ensure_matched_ranges_are_reported_in_order(
                            sorted_matches_rx,
                            &tx,
                            &progress,
                        )
                        .boxed_local(),
                    )
                } else {
                    None
                };

                futures::future::join_all(
                    [worker_pool.boxed_local()]
                        .into_iter()
                        .chain(buffer_snapshots)
                        .chain(ensure_matches_are_reported_in_order)
                        .chain(tasks),
                )
                .await;
                progress.finished.store(true, Ordering::Release);
            })
        });

        SearchResultsHandle {
            results: rx,
            matching_buffers,
            trigger_search,
            progress: results_progress,
        }
    }

    fn provide_search_paths(
        worktrees: Vec<Entity<Worktree>>,
        query: Arc<SearchQuery>,
        tx: Sender<InputPath>,
        results: Sender<oneshot::Receiver<(ProjectPath, MatchPositionHint)>>,
        results_tx: Sender<SearchResult>,
        progress: Arc<SearchProgress>,
    ) -> impl AsyncFnOnce(&mut AsyncApp) {
        async move |cx| {
            let scan_progress = progress.clone();
            let result = maybe!(async move {
                let gitignored_tracker = PathInclusionMatcher::new(query.clone());
                let include_ignored = query.include_ignored();
                for worktree in worktrees {
                    if scan_progress.limit_reached.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(directory) = query.directory()
                        && worktree.read_with(cx, |tree, _| tree.id()) != directory.worktree_id
                    {
                        continue;
                    }
                    let scan_complete = worktree.read_with(cx, |worktree, _| {
                        worktree.as_local().map(|local| local.scan_complete())
                    });
                    if let Some(scan_complete) = scan_complete {
                        let mut scan_complete = pin!(scan_complete);
                        if scan_complete.as_mut().now_or_never().is_none() {
                            _ = results_tx.send(SearchResult::WaitingForScan).await;
                            scan_complete.await;
                            if scan_progress.limit_reached.load(Ordering::Relaxed) {
                                break;
                            }
                            _ = results_tx.send(SearchResult::Searching).await;
                        }
                    }

                    let (mut snapshot, worktree_settings) = worktree
                        .read_with(cx, |this, _| {
                            Some((this.snapshot(), this.as_local()?.settings()))
                        })
                        .context("The worktree is not local")?;
                    if query.include_ignored() {
                        // Pre-fetch all of the ignored directories as they're going to be searched.
                        let mut entries_to_refresh = vec![];

                        for entry in snapshot.entries(query.include_ignored(), 0) {
                            if let Some(directory) = query.directory()
                                && !entry.path.starts_with(&directory.path)
                                && !directory.path.starts_with(&entry.path)
                            {
                                continue;
                            }
                            if gitignored_tracker.should_scan_gitignored_dir(
                                entry,
                                &snapshot,
                                &worktree_settings,
                            ) {
                                entries_to_refresh.push(entry.path.clone());
                            }
                        }
                        let barrier = worktree.update(cx, |this, _| {
                            let local = this.as_local_mut()?;
                            let barrier = entries_to_refresh
                                .into_iter()
                                .map(|path| local.add_path_prefix_to_scan(path).into_future())
                                .collect::<Vec<_>>();
                            Some(barrier)
                        });
                        if let Some(barriers) = barrier {
                            futures::future::join_all(barriers).await;
                        }
                        snapshot = worktree.read_with(cx, |this, _| this.snapshot());
                    }
                    let tx = tx.clone();
                    let results = results.clone();
                    let snapshot = Arc::new(snapshot);
                    let directory = query.directory().map(|directory| directory.path.clone());

                    cx.background_executor()
                        .spawn(async move {
                            for entry in snapshot.files(include_ignored, 0) {
                                if directory
                                    .as_ref()
                                    .is_some_and(|directory| !entry.path.starts_with(directory))
                                {
                                    continue;
                                }
                                let (should_scan_tx, should_scan_rx) = oneshot::channel();

                                let Ok(_) = tx
                                    .send(InputPath {
                                        entry: entry.clone(),
                                        snapshot: snapshot.clone(),
                                        should_scan_tx,
                                    })
                                    .await
                                else {
                                    return;
                                };
                                if results.send(should_scan_rx).await.is_err() {
                                    return;
                                };
                            }
                        })
                        .await;
                }
                anyhow::Ok(())
            })
            .await;
            progress.record_result(result);
        }
    }

    async fn maintain_sorted_search_results(
        rx: Receiver<oneshot::Receiver<(ProjectPath, MatchPositionHint)>>,
        paths_for_full_scan: Sender<(ProjectPath, MatchPositionHint)>,
        limit: usize,
        progress: Arc<SearchProgress>,
    ) {
        let mut rx = pin!(rx);
        let mut matched = 0;
        while let Some(mut next_path_result) = rx.next().await {
            if progress.limit_reached.load(Ordering::Relaxed) {
                break;
            }
            let Some((successful_path, line_hint)) = next_path_result.next().await else {
                // This file did not produce a match, hence skip it.
                continue;
            };
            if matched == limit {
                progress.limit_reached.store(true, Ordering::Relaxed);
                break;
            }
            if paths_for_full_scan
                .send((successful_path, line_hint))
                .await
                .is_err()
            {
                progress.failed.store(true, Ordering::Relaxed);
                return;
            };
            matched += 1;
        }
    }

    /// Background workers cannot open buffers by themselves, hence main thread will do it on their behalf.
    async fn open_buffers(
        buffer_store: Entity<BufferStore>,
        text_only: bool,
        rx: Receiver<(ProjectPath, MatchPositionHint)>,
        find_all_matches_tx: Sender<(Entity<Buffer>, MatchPositionHint)>,
        sorted_entryless_file_buffers: Vec<((u64, Arc<RelPath>), Entity<Buffer>)>,
        progress: Arc<SearchProgress>,
        mut cx: AsyncApp,
    ) {
        let mut entryless_file_buffers = sorted_entryless_file_buffers.into_iter().peekable();
        let mut rx = pin!(rx.ready_chunks(64));
        let buffer_progress = progress.clone();
        let result = maybe!(async move {
            while let Some(requested_paths) = rx.next().await {
                let line_hints: Vec<MatchPositionHint> =
                    requested_paths.iter().map(|(_, line)| *line).collect();
                let sort_keys: Vec<(u64, Arc<RelPath>)> = requested_paths
                    .iter()
                    .map(|(path, _)| (path.worktree_id.to_proto(), path.path.clone()))
                    .collect();
                let mut buffers = buffer_store.update(&mut cx, |this, cx| {
                    requested_paths
                        .into_iter()
                        .map(|(path, _)| {
                            if text_only {
                                this.open_for_text_search(path, cx)
                            } else {
                                this.open_buffer(path, cx)
                            }
                        })
                        .collect::<FuturesOrdered<_>>()
                });
                let mut line_hints = line_hints.into_iter();
                let mut sort_keys = sort_keys.into_iter();
                while let Some(buffer) = buffers.next().await {
                    let line_hint = line_hints.next().unwrap_or(MatchPositionHint::default());
                    if let Some(sort_key) = sort_keys.next() {
                        while let Some((_, entryless_buffer)) =
                            entryless_file_buffers.next_if(|(key, _)| *key < sort_key)
                        {
                            find_all_matches_tx
                                .send((entryless_buffer, MatchPositionHint::default()))
                                .await?;
                        }
                    }
                    // BufferStore opens a missing path as a new document. This path came from
                    // the worktree scan, so it must still refer to an existing file.
                    if let Some(buffer) = buffer.log_err()
                        && buffer.read_with(&cx, |buffer, _| {
                            buffer.file().is_some_and(|file| file.disk_state().exists())
                        })
                    {
                        find_all_matches_tx.send((buffer, line_hint)).await?;
                    } else {
                        buffer_progress.failed.store(true, Ordering::Relaxed);
                    }
                }
            }
            for (_, entryless_buffer) in entryless_file_buffers {
                find_all_matches_tx
                    .send((entryless_buffer, MatchPositionHint::default()))
                    .await?;
            }
            Result::<_, anyhow::Error>::Ok(())
        })
        .await;
        if result.is_err() {
            progress.failed.store(true, Ordering::Relaxed);
        }
    }

    async fn grab_buffer_snapshots(
        rx: Receiver<(Entity<Buffer>, MatchPositionHint)>,
        find_all_matches_tx: Sender<FindAllMatchesRequest>,
        results: Sender<oneshot::Receiver<(Entity<Buffer>, Vec<Range<language::Anchor>>)>>,
        progress: Arc<SearchProgress>,
        mut cx: AsyncApp,
    ) {
        let result = maybe!(async move {
            while let Ok((buffer, line_hint)) = rx.recv().await {
                let snapshot = buffer.read_with(&mut cx, |buffer, _| buffer.snapshot());
                let (tx, rx) = oneshot::channel();
                find_all_matches_tx
                    .send(FindAllMatchesRequest {
                        buffer,
                        snapshot,
                        line_hint,
                        report_matches: tx,
                    })
                    .await?;
                results.send(rx).await?;
            }
            debug_assert!(rx.is_empty());
            Result::<_, anyhow::Error>::Ok(())
        })
        .await;
        if result.is_err() {
            progress.failed.store(true, Ordering::Relaxed);
        }
    }

    async fn ensure_matched_ranges_are_reported_in_order(
        rx: Receiver<oneshot::Receiver<(Entity<Buffer>, Vec<Range<language::Anchor>>)>>,
        tx: &Sender<SearchResult>,
        progress: &SearchProgress,
    ) {
        use postage::stream::Stream;
        let mut matched_buffers = 0;
        let mut matches = 0;
        while let Ok(mut next_buffer_matches) = rx.recv().await {
            let Some((buffer, ranges)) = next_buffer_matches.recv().await else {
                progress.failed.store(true, Ordering::Relaxed);
                continue;
            };
            matched_buffers += 1;
            matches += ranges.len();
            if tx
                .send(SearchResult::Buffer { buffer, ranges })
                .await
                .is_err()
            {
                progress.failed.store(true, Ordering::Relaxed);
                return;
            }
            // The last candidate may be the first one over either cumulative limit.
            if matched_buffers > Self::MAX_SEARCH_RESULT_FILES
                || matches > Self::MAX_SEARCH_RESULT_RANGES
            {
                progress.limit_reached.store(true, Ordering::Relaxed);
                break;
            }
        }
        if progress.limit_reached.load(Ordering::Relaxed) {
            _ = tx.send(SearchResult::LimitReached).await;
        }
    }

    fn all_loaded_buffers(&self, search_query: &SearchQuery, cx: &App) -> Vec<Entity<Buffer>> {
        let worktree_store = self.worktree_store.read(cx);
        let mut buffers = search_query
            .buffers()
            .into_iter()
            .flatten()
            .filter(|buffer| {
                let b = buffer.read(cx);
                if let Some(directory) = search_query.directory()
                    && !b.file().is_some_and(|file| {
                        file.worktree_id(cx) == directory.worktree_id
                            && file.path().starts_with(&directory.path)
                    })
                {
                    return false;
                }
                if let Some(file) = b.file() {
                    if file.disk_state().is_deleted() {
                        return false;
                    }
                    if !search_query.match_path(file.path()) {
                        return false;
                    }
                    if !search_query.include_ignored()
                        && let Some(entry) = b
                            .entry_id(cx)
                            .and_then(|entry_id| worktree_store.entry_for_id(entry_id, cx))
                        && entry.is_ignored
                    {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect::<Vec<_>>();
        buffers.sort_by_cached_key(|buffer| path_key_sort_key(buffer, cx));
        buffers.dedup_by_key(|buffer| buffer.entity_id());

        buffers
    }
}

fn path_key_sort_key(
    buffer: &Entity<Buffer>,
    cx: &App,
) -> (Option<u64>, Option<Arc<RelPath>>, String) {
    let buffer = buffer.read(cx);
    match buffer.file() {
        Some(file) => (
            Some(file.worktree_id(cx).to_proto()),
            Some(file.path().clone()),
            String::new(),
        ),
        None => (None, None, buffer.remote_id().to_string()),
    }
}

struct Worker {
    query: Arc<SearchQuery>,
    open_buffers: Arc<HashMap<ProjectEntryId, Rope>>,
    candidates: FindSearchCandidates,
    progress: Arc<SearchProgress>,
    /// Ok, we're back in background: run full scan & find all matches in a given buffer snapshot.
    /// Then, when you're done, share them via the channel you were given.
    find_all_matches_rx: Receiver<FindAllMatchesRequest>,
}

impl Worker {
    async fn run(self) {
        let (
            input_paths_rx,
            confirm_contents_will_match_rx,
            mut confirm_contents_will_match_tx,
            fs,
        ) = match self.candidates {
            FindSearchCandidates::Local {
                fs,
                input_paths_rx,
                confirm_contents_will_match_rx,
                confirm_contents_will_match_tx,
            } => (
                input_paths_rx,
                confirm_contents_will_match_rx,
                confirm_contents_will_match_tx,
                Some(fs),
            ),
            FindSearchCandidates::Remote | FindSearchCandidates::OpenBuffersOnly => {
                (unbounded().1, unbounded().1, unbounded().0, None)
            }
        };
        // WorkerA: grabs a request for "find all matches in file/a" <- takes 5 minutes
        // right after: WorkerB: grabs a request for "find all matches in file/b" <- takes 5 seconds
        let mut find_all_matches = pin!(self.find_all_matches_rx.fuse());
        let mut find_first_match = pin!(confirm_contents_will_match_rx.fuse());
        let mut scan_path = pin!(input_paths_rx.fuse());
        let mut file_start = Vec::new();

        loop {
            let handler = RequestHandler {
                query: &self.query,
                open_entries: &self.open_buffers,
                fs: fs.as_deref(),
                confirm_contents_will_match_tx: &confirm_contents_will_match_tx,
                progress: &self.progress,
            };
            // Whenever we notice that some step of a pipeline is closed, we don't want to close subsequent
            // steps straight away. Another worker might be about to produce a value that will
            // be pushed there, thus we'll replace current worker's pipe with a dummy one.
            // That way, we'll only ever close a next-stage channel when ALL workers do so.
            select_biased! {
                find_all_matches = find_all_matches.next() => {
                    let Some(matches) = find_all_matches else {
                        continue;
                    };
                    handler.handle_find_all_matches(matches).await;
                },
                find_first_match = find_first_match.next() => {
                    if let Some(entry) = find_first_match {
                        handler.handle_find_first_match(entry, &mut file_start).await;
                    }
                },
                scan_path = scan_path.next() => {
                    if let Some(path_to_scan) = scan_path {
                        handler.handle_scan_path(path_to_scan).await;
                    } else {
                        // If we're the last worker to notice that this is not producing values, close the upstream.
                        confirm_contents_will_match_tx = bounded(1).0;
                    }

                 }
                 complete => {
                     break
                },

            }
        }
    }
}

struct RequestHandler<'worker> {
    query: &'worker SearchQuery,
    fs: Option<&'worker dyn Fs>,
    open_entries: &'worker HashMap<ProjectEntryId, Rope>,
    confirm_contents_will_match_tx: &'worker Sender<MatchingEntry>,
    progress: &'worker SearchProgress,
}

impl RequestHandler<'_> {
    async fn handle_find_all_matches(&self, request: FindAllMatchesRequest) {
        let FindAllMatchesRequest {
            buffer,
            snapshot,
            line_hint,
            mut report_matches,
        } = request;
        let range_offset = match line_hint {
            // Slicing at the first match would remove lookbehind and change boundary assertions.
            _ if self.query.is_regex() => 0,
            MatchPositionHint::Line(line_number) if line_number > 0 => {
                snapshot.point_to_offset(Point::new(line_number, 0))
            }
            MatchPositionHint::ByteOffset(offset) => offset,
            _ => 0,
        };

        let subrange = (range_offset > 0).then(|| range_offset..snapshot.len());
        // One over the limit, so the results stream can detect that it was exceeded.
        let max_matches = Search::MAX_SEARCH_RESULT_RANGES + 1;
        let Some(matches) = self
            .query
            .try_search_with_limit(&snapshot, subrange, max_matches)
            .await
            .log_err()
        else {
            self.progress.failed.store(true, Ordering::Relaxed);
            return;
        };
        let ranges = matches
            .into_iter()
            .map(|range| {
                snapshot.anchor_before(range.start + range_offset)
                    ..snapshot.anchor_after(range.end + range_offset)
            })
            .collect::<Vec<_>>();

        _ = report_matches.send((buffer, ranges)).await;
    }

    async fn handle_find_first_match(&self, mut entry: MatchingEntry, file_start: &mut Vec<u8>) {
        if self.progress.limit_reached.load(Ordering::Relaxed) {
            return;
        }
        let result = async move {
            let abs_path = entry.worktree_root.join(entry.path.path.as_std_path());
            let fs = self
                .fs
                .context("Trying to query filesystem in remote project search")?;
            let mut file = fs.open_sync(&abs_path).await?;

            const HEADER_BYTES: usize = 8 * 1024;
            file_start.clear();
            (&mut *file)
                .take(HEADER_BYTES as u64)
                .read_to_end(file_start)?;
            let (bom_encoding, byte_content) =
                decode_byte_header(&file_start[..file_start.len().min(FILE_ANALYSIS_BYTES)]);
            if byte_content == ByteContent::Binary {
                log::debug!("Skipping binary file {abs_path:?}");
                return Ok(());
            }

            let is_plain_utf8 = bom_encoding.is_none()
                && byte_content == ByteContent::Unknown
                && is_utf8_prefix(file_start);
            let encoding = bom_encoding.or(byte_content.encoding());

            let first_match = if is_plain_utf8 {
                match self
                    .query
                    .detect(&mut Cursor::new(file_start.as_slice()).chain(&mut *file))
                    .await
                {
                    Ok(line_hint) => line_hint,
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == ErrorKind::InvalidData) =>
                    {
                        self.detect_in_decoded_file(&mut *file, encoding).await?
                    }
                    Err(error) => return Err(error),
                }
            } else {
                self.detect_in_decoded_file(&mut *file, encoding).await?
            };

            if first_match.is_some() {
                // Yes, we should scan the whole file.
                entry
                    .should_scan_tx
                    .send((entry.path, MatchPositionHint::default()))
                    .await?;
            }
            anyhow::Ok(())
        }
        .await;
        self.progress.record_result(result);
    }

    async fn detect_in_decoded_file(
        &self,
        file: &mut (dyn ReadSeek + Send),
        encoding: Option<&'static Encoding>,
    ) -> anyhow::Result<Option<MatchPositionHint>> {
        file.rewind()?;
        let encoding = match encoding {
            Some(encoding) => encoding,
            None => {
                let encoding = detect_encoding(file).await?;
                file.rewind()?;
                encoding
            }
        };
        self.query
            .detect(&mut DecodingReader::new(file, encoding))
            .await
    }

    async fn handle_scan_path(&self, req: InputPath) {
        if self.progress.limit_reached.load(Ordering::Relaxed) {
            return;
        }
        let result = maybe!(async move {
            let InputPath {
                entry,
                snapshot,
                mut should_scan_tx,
            } = req;

            if entry.is_fifo || !entry.is_file() {
                return Ok(());
            }

            if self.query.filters_path() {
                let matched_path = if self.query.match_full_paths() {
                    let mut full_path = snapshot.root_name().to_owned();
                    full_path.push(&entry.path);
                    self.query.match_path(&full_path)
                } else {
                    self.query.match_path(&entry.path)
                };
                if !matched_path {
                    return Ok(());
                }
            }

            if let Some(text) = self.open_entries.get(&entry.id) {
                if self
                    .query
                    .detect(&mut text.bytes_in_range(0..text.len()))
                    .await?
                    .is_none()
                {
                    return Ok(());
                }
                should_scan_tx
                    .send((
                        ProjectPath {
                            worktree_id: snapshot.id(),
                            path: entry.path.clone(),
                        },
                        MatchPositionHint::default(),
                    ))
                    .await?;
            } else {
                self.confirm_contents_will_match_tx
                    .send(MatchingEntry {
                        should_scan_tx: should_scan_tx,
                        worktree_root: snapshot.abs_path().clone(),
                        path: ProjectPath {
                            worktree_id: snapshot.id(),
                            path: entry.path.clone(),
                        },
                    })
                    .await?;
            }

            anyhow::Ok(())
        })
        .await;
        self.progress.record_result(result);
    }
}

fn is_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    }
}

struct InputPath {
    entry: Entry,
    snapshot: Arc<Snapshot>,
    should_scan_tx: oneshot::Sender<(ProjectPath, MatchPositionHint)>,
}

struct MatchingEntry {
    worktree_root: Arc<Path>,
    path: ProjectPath,
    should_scan_tx: oneshot::Sender<(ProjectPath, MatchPositionHint)>,
}

struct FindAllMatchesRequest {
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
    line_hint: MatchPositionHint,
    report_matches: oneshot::Sender<(Entity<Buffer>, Vec<Range<language::Anchor>>)>,
}

/// This struct encapsulates the logic to decide whether a given gitignored directory should be
/// scanned based on include/exclude patterns of a search query (as include/exclude parameters may match paths inside it).
/// It is kind-of doing an inverse of glob. Given a glob pattern like `src/**/` and a parent path like `src`, we need to decide whether the parent
/// may contain glob hits.
pub struct PathInclusionMatcher {
    included: BTreeSet<PathBuf>,
    query: Arc<SearchQuery>,
}

impl PathInclusionMatcher {
    pub fn new(query: Arc<SearchQuery>) -> Self {
        let mut included = BTreeSet::new();
        // To do an inverse glob match, we split each glob into it's prefix and the glob part.
        // For example, `src/**/*.rs` becomes `src/` and `**/*.rs`. The glob part gets dropped.
        // Then, when checking whether a given directory should be scanned, we check whether it is a non-empty substring of any glob prefix.
        if query.filters_path() {
            included.extend(
                query
                    .files_to_include()
                    .sources()
                    .flat_map(|glob| Some(wax::Glob::new(glob).ok()?.partition().0)),
            );
        }
        Self { included, query }
    }

    pub fn should_scan_gitignored_dir(
        &self,
        entry: &Entry,
        snapshot: &Snapshot,
        worktree_settings: &WorktreeSettings,
    ) -> bool {
        if !entry.is_ignored || !entry.kind.is_unloaded() {
            return false;
        }
        if !self.query.include_ignored() {
            return false;
        }
        if worktree_settings.is_path_excluded(&entry.path) {
            return false;
        }
        if !self.query.filters_path() {
            return true;
        }

        let as_abs_path = LazyCell::new(move || snapshot.absolutize(&entry.path));
        let entry_path = &entry.path;
        // 3. Check Exclusions (Pruning)
        // If the current path is a child of an excluded path, we stop.
        let is_excluded = self.path_is_definitely_excluded(&entry_path, snapshot);

        if is_excluded {
            return false;
        }

        // 4. Check Inclusions (Traversal)
        if self.included.is_empty() {
            return true;
        }

        // We scan if the current path is a descendant of an include prefix
        // OR if the current path is an ancestor of an include prefix (we need to go deeper to find it).
        let is_included = self.included.iter().any(|prefix| {
            let (prefix_matches_entry, entry_matches_prefix) = if prefix.is_absolute() {
                (
                    prefix.starts_with(&**as_abs_path),
                    as_abs_path.starts_with(prefix),
                )
            } else {
                RelPath::new(prefix, snapshot.path_style()).map_or((false, false), |prefix| {
                    (
                        prefix.starts_with(entry_path),
                        entry_path.starts_with(&prefix),
                    )
                })
            };

            // Logic:
            // 1. entry_matches_prefix: We are inside the target zone (e.g. glob: src/, current: src/lib/). Keep scanning.
            // 2. prefix_matches_entry: We are above the target zone (e.g. glob: src/foo/, current: src/). Keep scanning to reach foo.
            prefix_matches_entry || entry_matches_prefix
        });

        is_included
    }
    fn path_is_definitely_excluded(&self, path: &RelPath, snapshot: &Snapshot) -> bool {
        if !self.query.files_to_exclude().sources().next().is_none() {
            let mut path = if self.query.match_full_paths() {
                let mut full_path = snapshot.root_name().to_owned();
                full_path.push(path);
                full_path
            } else {
                path.to_owned()
            };
            loop {
                if self.query.files_to_exclude().is_match(&path) {
                    return true;
                } else if !path.pop() {
                    return false;
                }
            }
        } else {
            false
        }
    }
}

type IsTerminating = bool;
/// Adaptive batcher that starts eager (small batches) and grows batch size
/// when items arrive quickly, reducing RPC overhead while preserving low latency
/// for slow streams.
pub struct AdaptiveBatcher<T> {
    items: Sender<T>,
    flush_batch: Sender<IsTerminating>,
    _batch_task: Task<()>,
}

impl<T: 'static + Send> AdaptiveBatcher<T> {
    pub fn new(cx: &BackgroundExecutor) -> (Self, Receiver<Vec<T>>) {
        let (items, rx) = unbounded();
        let (batch_tx, batch_rx) = unbounded();
        let (flush_batch_tx, flush_batch_rx) = unbounded();
        let flush_batch = flush_batch_tx.clone();
        let executor = cx.clone();
        let _batch_task = cx.spawn_with_priority(gpui::Priority::High, async move {
            let mut current_batch = vec![];
            let mut items_produced_so_far = 0_u64;

            let mut _schedule_flush_after_delay: Option<Task<()>> = None;
            let _time_elapsed_since_start_of_search = std::time::Instant::now();
            let mut flush = pin!(flush_batch_rx);
            let mut terminating = false;
            loop {
                select_biased! {
                    item = rx.recv().fuse() => {
                        match item {
                            Ok(new_item) => {
                                let is_fresh_batch = current_batch.is_empty();
                                items_produced_so_far += 1;
                                current_batch.push(new_item);
                                if is_fresh_batch {
                                    // Chosen arbitrarily based on some experimentation with plots.
                                    let desired_duration_ms = (20 * (items_produced_so_far + 2).ilog2() as u64).min(300);
                                    let desired_duration = Duration::from_millis(desired_duration_ms);
                                    let _executor = executor.clone();
                                    let _flush = flush_batch_tx.clone();
                                    let new_timer = executor.spawn_with_priority(Priority::High, async move {
                                        _executor.timer(desired_duration).await;
                                        _ = _flush.send(false).await;
                                    });
                                    _schedule_flush_after_delay = Some(new_timer);
                                }
                            }
                            Err(_) => {
                                // Items channel closed - send any remaining batch before exiting
                                if !current_batch.is_empty() {
                                    _ = batch_tx.send(std::mem::take(&mut current_batch)).await;
                                }
                                break;
                            }
                        }
                    }
                    should_break_afterwards = flush.next() => {
                        if !current_batch.is_empty() {
                            _ = batch_tx.send(std::mem::take(&mut current_batch)).await;
                            _schedule_flush_after_delay = None;
                        }
                        if should_break_afterwards.unwrap_or_default() {
                            terminating = true;
                        }
                    }
                    complete => {
                        break;
                    }
                }
                if terminating {
                    // Drain any remaining items before exiting
                    while let Ok(new_item) = rx.try_recv() {
                        current_batch.push(new_item);
                    }
                    if !current_batch.is_empty() {
                        _ = batch_tx.send(std::mem::take(&mut current_batch)).await;
                    }
                    break;
                }
            }
        });
        let this = Self {
            items,
            _batch_task,
            flush_batch,
        };
        (this, batch_rx)
    }

    pub async fn push(&self, item: T) {
        _ = self.items.send(item).await;
    }

    pub async fn flush(self) {
        _ = self.flush_batch.send(true).await;
        self._batch_task.await;
    }
}

#[cfg(test)]
mod tests;
