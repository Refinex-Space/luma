use super::{Repository, RepositoryEvent, RepositoryId, RepositoryState};
use anyhow::{Context as _, Result, ensure};
use async_lock::Mutex;
use futures::{TryStreamExt as _, future::BoxFuture};
use git::{
    Oid,
    repository::{GitRepository, LogSource, TimelineCommit, TimelineSource},
};
use gpui::{App, Entity, Task, WeakEntity};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs::File,
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const MAX_INDEX: usize = 256 * 1024 * 1024;
const BLOCK_SIZE: usize = 256 * 1024;
const CHANGED: &str = "Repository history changed during pagination";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct References([u8; 32]);

impl References {
    pub(super) async fn read(backend: &dyn GitRepository) -> Option<Self> {
        let starts = match backend.timeline_references().await {
            Ok(starts) => starts?,
            Err(_) => {
                log::debug!("Reference check unavailable, reading Git history directly");
                return None;
            }
        };
        let mut digest = Sha256::new();
        for oid in starts {
            digest.update(oid.as_bytes());
        }
        Some(Self(digest.finalize().into()))
    }
}

/// A position in the unfiltered traversal, including the first match not
/// shown yet. The object lets a continuation detect a shifted history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelineCursor {
    offset: usize,
    expected: Oid,
}

#[derive(Default)]
pub struct TimelinePage {
    pub commits: Vec<TimelineCommit>,
    pub next: Option<TimelineCursor>,
}

pub struct TimelineQuery {
    terms: Vec<String>,
    after: Option<TimelineCursor>,
    limit: usize,
}

impl TimelineQuery {
    pub fn new(repository: &str, text: &str, after: Option<TimelineCursor>, limit: usize) -> Self {
        let repository = repository.to_lowercase();
        let mut terms = text
            .split_whitespace()
            .map(str::to_lowercase)
            .filter(|term| !repository.contains(term))
            .collect::<Vec<_>>();
        terms.sort_unstable();
        terms.dedup();
        terms.sort_by_key(|term| std::cmp::Reverse(term.len()));
        Self {
            terms,
            after,
            limit,
        }
    }

    fn graph_member(&self, repository: &Repository) -> Option<(Oid, References)> {
        if self.after.is_some() {
            return None;
        }
        let [text] = self.terms.as_slice() else {
            return None;
        };
        if !matches!(text.len(), 40 | 64) {
            return None;
        }
        let oid = text.parse().ok()?;
        // Object existence alone would expose dangling commits. Only promote
        // a hash that a visible, unfiltered traversal already encountered.
        repository
            .initial_graph_data
            .iter()
            .find_map(|((source, _), graph)| {
                let references = graph.timeline_references?;
                (*source == LogSource::All
                    && graph.error.is_none()
                    && graph.commit_oid_to_index.contains_key(&oid))
                .then_some((oid, references))
            })
    }

    fn offset(&self) -> usize {
        self.after.map_or(0, |cursor| cursor.offset)
    }

    fn matches(&self, key: &str) -> bool {
        self.terms.iter().all(|term| key.contains(term))
    }

    fn add(&self, page: &mut TimelinePage, offset: usize, commit: TimelineCommit) -> Result<()> {
        if page.commits.is_empty()
            && let Some(cursor) = self.after
        {
            ensure!(
                cursor.offset == offset && cursor.expected == commit.sha,
                CHANGED
            );
        }
        if page.commits.len() < self.limit {
            page.commits.push(commit);
        } else {
            page.next = Some(TimelineCursor {
                offset,
                expected: commit.sha,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct Batch {
    keys: String,
    records: String,
    last: Option<Oid>,
    count: usize,
}

impl Batch {
    fn append(&mut self, commit: &TimelineCommit) -> Result<&str> {
        let start = self.keys.len();
        write!(
            self.keys,
            "{} {}\n{}\0",
            commit.sha,
            commit.author.to_lowercase(),
            commit.subject.to_lowercase()
        )?;
        write!(
            self.records,
            "{}\0{}\0{}\0",
            commit.timestamp, commit.author, commit.subject
        )?;
        self.last = Some(commit.sha);
        self.count += 1;
        self.keys
            .get(start..)
            .and_then(|row| row.strip_suffix('\0'))
            .context("Missing timeline record")
    }

    fn full(&self) -> bool {
        self.keys.len() + self.records.len() >= BLOCK_SIZE || self.count >= 1024
    }
}

struct Block {
    offset: u64,
    first: usize,
    count: usize,
    keys: usize,
    records: usize,
}

// Only offsets live in memory. An anonymous file contains the search strings
// before the original display values so a miss can skip decoding the block.
struct Index {
    file: File,
    budget: Arc<AtomicUsize>,
    bytes: usize,
    count: usize,
    last: Option<Oid>,
    blocks: Vec<Block>,
    complete: bool,
    sealed: bool,
}

impl Drop for Index {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Index {
    fn open(budget: Arc<AtomicUsize>) -> Result<Self> {
        Ok(Self {
            file: tempfile::tempfile()?,
            budget,
            bytes: 0,
            count: 0,
            last: None,
            blocks: Vec::new(),
            complete: false,
            sealed: false,
        })
    }

    fn append(&mut self, batch: &Batch) -> Result<()> {
        if batch.count == 0 || self.sealed {
            return Ok(());
        }
        let size = batch.keys.len() + batch.records.len();
        if self
            .budget
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                bytes.checked_add(size).filter(|sum| *sum <= MAX_INDEX)
            })
            .is_err()
        {
            self.sealed = true;
            return Ok(());
        }
        let offset = self.bytes as u64;
        // A failed write drops the whole index and releases this reservation.
        self.bytes += size;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(batch.keys.as_bytes())?;
        self.file.write_all(batch.records.as_bytes())?;
        self.blocks.push(Block {
            offset,
            first: self.count,
            count: batch.count,
            keys: batch.keys.len(),
            records: batch.records.len(),
        });
        self.last = batch.last;
        self.count += batch.count;
        Ok(())
    }

    async fn search(&mut self, query: &TimelineQuery) -> Result<TimelinePage> {
        let mut page = TimelinePage::default();
        let mut bytes = Vec::new();
        let mut records = Vec::new();
        for block in &self.blocks {
            if block.first + block.count <= query.offset() {
                continue;
            }
            smol::future::yield_now().await;
            self.file.seek(SeekFrom::Start(block.offset))?;
            bytes.resize(block.keys, 0);
            self.file.read_exact(&mut bytes)?;
            let keys = std::str::from_utf8(&bytes)?;
            if !query.matches(keys) {
                continue;
            }
            records.resize(block.records, 0);
            self.file.read_exact(&mut records)?;
            let mut fields = std::str::from_utf8(&records)?.split_terminator('\0');
            for (index, key) in keys.split_terminator('\0').enumerate() {
                let timestamp = fields.next().context("Missing commit time")?;
                let author = fields.next().context("Missing commit author")?;
                let subject = fields.next().context("Missing commit subject")?;
                let offset = block.first + index;
                if offset < query.offset() || !query.matches(key) {
                    continue;
                }
                let (sha, _) = key.split_once(' ').context("Missing commit id")?;
                query.add(
                    &mut page,
                    offset,
                    TimelineCommit {
                        sha: sha.parse()?,
                        timestamp: timestamp.parse()?,
                        author: author.to_owned().into(),
                        subject: subject.to_owned().into(),
                    },
                )?;
                if page.next.is_some() {
                    return Ok(page);
                }
            }
        }
        Ok(page)
    }
}

#[derive(Default)]
struct History {
    references: Option<References>,
    index: Option<Index>,
    disable_index: bool,
}

impl History {
    fn unavailable(&mut self) {
        self.index = None;
        self.disable_index = true;
        log::debug!("Timeline index unavailable, reading Git directly");
    }

    fn save(&mut self, batch: &mut Batch) {
        if let Some(index) = &mut self.index
            && index.append(batch).is_err()
        {
            self.unavailable();
        }
        batch.keys.clear();
        batch.records.clear();
        batch.last = None;
        batch.count = 0;
    }

    async fn page(
        &mut self,
        backend: &dyn GitRepository,
        query: &TimelineQuery,
        budget: Arc<AtomicUsize>,
        graph_member: Option<(Oid, References)>,
        on_first: impl FnOnce(TimelineCommit),
    ) -> Result<TimelinePage> {
        if query.limit == 0 {
            return Ok(TimelinePage::default());
        }
        // External changes to tags need not emit a branch or HEAD event.
        // Overlap the check with the anonymous-file read, but publish nothing
        // from a previous traversal until both sets of starting objects agree.
        let current = References::read(backend);
        let (references, cached) = if let Some(index) = &mut self.index {
            let (references, page) = futures::join!(current, index.search(query));
            (references, Some(page))
        } else {
            (current.await, None)
        };
        let changed = references != self.references;
        self.references = references;
        if changed || references.is_none() {
            self.index = None;
            ensure!(!changed || query.after.is_none(), CHANGED);
        }
        if self.index.is_none() && !self.disable_index && references.is_some() {
            match Index::open(budget) {
                Ok(index) => self.index = Some(index),
                Err(_) => self.unavailable(),
            }
        }
        let mut page = TimelinePage::default();
        if !changed && let Some((index, cached)) = self.index.as_ref().zip(cached) {
            match cached {
                Ok(matches) => {
                    page = matches;
                    if index.complete || page.next.is_some() {
                        ensure!(query.after.is_none() || !page.commits.is_empty(), CHANGED);
                        return Ok(page);
                    }
                }
                Err(_) => self.unavailable(),
            }
        }
        let mut first = (query.after.is_none() && !query.terms.is_empty()).then_some(on_first);
        if let Some(hit) = page.commits.first()
            && let Some(notify) = first.take()
        {
            notify(hit.clone());
        }
        if first.is_some()
            && let Some((oid, graph_references)) = graph_member
            && Some(graph_references) == references
        {
            let result = backend
                .timeline_commits(TimelineSource::Commit(oid))
                .try_collect::<Vec<_>>()
                .await;
            match result {
                Ok(entries) => {
                    if let [hit] = entries.as_slice()
                        && hit.sha == oid
                        && let Some(notify) = first.take()
                    {
                        notify(hit.clone());
                        smol::future::yield_now().await;
                    }
                }
                Err(_) => log::debug!("Commit lookup unavailable, checking repository history"),
            }
        }
        let covered = self.index.as_ref().map_or(0, |data| data.count);
        let mut offset = query.offset().max(covered);
        if let Some(index) = &mut self.index
            && offset > covered
        {
            // A cursor may outlive an evicted cache. Do not record the tail
            // of a traversal as if it started at the first commit.
            index.sealed = true;
        }
        // Re-read one object when extending a prefix. A concurrent ref change
        // must not splice two different traversals into one index.
        let previous = self
            .index
            .as_ref()
            .filter(|_| covered == offset)
            .and_then(|data| data.last);
        let overlap = usize::from(previous.is_some());
        let limit = query.terms.is_empty().then(|| {
            query
                .limit
                .saturating_sub(page.commits.len())
                .saturating_add(1 + overlap)
        });
        let mut stream = backend.timeline_commits(TimelineSource::History {
            offset: offset.saturating_sub(overlap),
            limit,
        });
        if let Some(previous) = previous {
            ensure!(
                stream
                    .try_next()
                    .await?
                    .is_some_and(|entry| entry.sha == previous),
                CHANGED
            );
        }
        let mut batch = Batch::default();
        while let Some(commit) = stream.try_next().await? {
            if query.matches(batch.append(&commit)?) {
                if let Some(notify) = first.take() {
                    notify(commit.clone());
                    smol::future::yield_now().await;
                }
                query.add(&mut page, offset, commit)?;
            }
            offset += 1;
            if page.next.is_some() {
                self.save(&mut batch);
                return Ok(page);
            }
            if batch.full() {
                self.save(&mut batch);
                smol::future::yield_now().await;
            }
        }
        self.save(&mut batch);
        if let Some(index) = &mut self.index {
            index.complete = !index.sealed && index.count == offset;
        }
        ensure!(query.after.is_none() || !page.commits.is_empty(), CHANGED);
        Ok(page)
    }
}

struct Reader {
    repository: WeakEntity<Repository>,
    history: Arc<Mutex<History>>,
    recheck: Option<Task<()>>,
}

/// A panel owns its cached prefixes. Closing it releases all temporary files.
#[derive(Default)]
pub struct TimelineSession {
    readers: BTreeMap<RepositoryId, Reader>,
    budget: Arc<AtomicUsize>,
}

impl TimelineSession {
    pub fn invalidate(&mut self, root: RepositoryId) {
        self.readers.remove(&root);
    }

    pub fn check_references(&mut self, root: RepositoryId, cx: &App) {
        let Some(reader) = self.readers.get_mut(&root) else {
            return;
        };
        let Some(repository) = reader.repository.upgrade() else {
            return;
        };
        let repo = repository.read(cx);
        // The watcher coalesces tag, branch and index writes. Recheck
        // only active roots and leave the list alone for index-only edits.
        let repository = reader.repository.clone();
        let state = repo.repository_state.clone();
        let history = reader.history.clone();
        reader.recheck = Some(cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(100))
                .await;
            let Ok(RepositoryState::Local(local)) = state.await else {
                return;
            };
            let changed = cx
                .background_executor()
                .spawn(async move {
                    let previous = history.lock().await.references;
                    previous.is_none() || previous != References::read(local.backend.as_ref()).await
                })
                .await;
            if changed && let Some(repository) = repository.upgrade() {
                repository.update(cx, |_, cx| cx.emit(RepositoryEvent::TagsChanged));
            }
        }));
    }

    pub fn page(
        &mut self,
        repository: &Entity<Repository>,
        query: TimelineQuery,
        cx: &App,
        on_first: impl FnOnce(TimelineCommit) + Send + 'static,
    ) -> BoxFuture<'static, Result<TimelinePage>> {
        let state = repository.read(cx).repository_state.clone();
        let id = repository.read(cx).id;
        let reader = self.readers.entry(id).or_insert_with(|| Reader {
            repository: repository.downgrade(),
            history: Default::default(),
            recheck: None,
        });
        if reader.repository != repository.downgrade() {
            reader.repository = repository.downgrade();
            reader.history = Default::default();
            reader.recheck = None;
        }
        let history = reader.history.clone();
        let graph_member = query.graph_member(repository.read(cx));
        let budget = self.budget.clone();
        Box::pin(async move {
            let Ok(RepositoryState::Local(local)) = state.await else {
                anyhow::bail!("Local Git history required")
            };
            let mut history = history.lock().await;
            let result = history
                .page(
                    local.backend.as_ref(),
                    &query,
                    budget,
                    graph_member,
                    on_first,
                )
                .await;
            if result.is_err() {
                history.index = None;
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(number: usize, subject: &str) -> Result<TimelineCommit> {
        Ok(TimelineCommit {
            sha: format!("{number:040x}").parse()?,
            timestamp: 1700000000 + number as i64,
            author: "Lée Lin".into(),
            subject: subject.to_owned().into(),
        })
    }

    #[test]
    fn timeline_query_combines_owners_names_hashes_and_literals_across_blocks() -> Result<()> {
        smol::block_on(async {
            let budget = Arc::new(AtomicUsize::default());
            let mut index = Index::open(budget.clone())?;
            let mut batch = Batch::default();
            for number in 0..=5000 {
                let text = match number {
                    0 => "",
                    353 | 2049 | 4999 => "Change requests [v2.0] 快照",
                    4003 => "--grep=literal * + ?",
                    _ => "Routine",
                };
                batch.append(&commit(number, text)?)?;
                if batch.full() {
                    index.append(&batch)?;
                    batch = Batch::default();
                }
            }
            index.append(&batch)?;
            let search = |query, after, limit| TimelineQuery::new("ui", query, after, limit);
            let first = index.search(&search("UI lée Req", None, 2)).await?;
            assert_eq!(first.commits.len(), 2);
            assert_eq!(
                first.commits.first(),
                Some(&commit(353, "Change requests [v2.0] 快照")?)
            );
            let rest = index.search(&search("ui LÉE req", first.next, 2)).await?;
            assert_eq!(rest.commits.len(), 1);
            assert!(rest.next.is_none());
            let hash = index
                .search(&search("ui 快照 00000161 [V2.0]", None, 10))
                .await?;
            assert_eq!(hash.commits, first.commits[..1]);
            assert!(
                index
                    .search(&search("server 快照", None, 10))
                    .await?
                    .commits
                    .is_empty()
            );
            assert_eq!(
                index
                    .search(&search("--grep=literal * + ?", None, 10))
                    .await?
                    .commits
                    .len(),
                1
            );
            assert_eq!(
                index.search(&search(" ", None, 1)).await?.commits.first(),
                Some(&commit(0, "")?)
            );
            assert!(budget.load(Ordering::Relaxed) > 0);
            drop(index);
            assert_eq!(budget.load(Ordering::Relaxed), 0);
            Ok(())
        })
    }

    #[test]
    fn timeline_index_seals_at_shared_budget_and_releases_only_its_own_charge() -> Result<()> {
        let budget = Arc::new(AtomicUsize::new(MAX_INDEX - 1));
        let mut index = Index::open(budget.clone())?;
        let mut batch = Batch::default();
        batch.append(&commit(15, "abc")?)?;
        index.append(&batch)?;
        assert!(index.sealed && !index.complete && index.count == 0);
        drop(index);
        assert_eq!(budget.load(Ordering::Relaxed), MAX_INDEX - 1);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    #[ignore = "Requires an explicit, read-only local Git history and a known older commit"]
    async fn timeline_benchmark_local_history(cx: &mut gpui::TestAppContext) {
        benchmark(cx)
            .await
            .expect("Read-only Git history benchmark");
    }

    #[cfg(target_os = "macos")]
    async fn benchmark(cx: &mut gpui::TestAppContext) -> Result<()> {
        use std::{env, path::PathBuf, time::Instant};
        let root = PathBuf::from(env::var("LUMA_TIMELINE_ROOT")?);
        ensure!(
            root.is_absolute()
                && root.canonicalize()? == root
                && root.join(".git").symlink_metadata()?.is_dir()
        );
        let count = env::var("LUMA_TIMELINE_COUNT")?.parse::<usize>()?;
        let needle = env::var("LUMA_TIMELINE_COMMIT")?.parse::<Oid>()?;
        let name = root
            .file_name()
            .and_then(|name| name.to_str())
            .context("Repository")?;
        let repository = git::repository::RealGitRepository::new(
            &root.join(".git"),
            None,
            Some("/usr/bin/git".into()),
            cx.executor(),
        )?;
        let mut history = History::default();
        let budget = Arc::new(AtomicUsize::default());
        cx.executor().allow_parking();
        let mut cursor = None;
        let mut first = Vec::new();
        for scenario in [
            "first", "older", "deep", "miss", "warm", "miss", "warm", "miss", "warm",
        ] {
            let text = match scenario {
                "first" | "older" => String::new(),
                "miss" => "LumaNoMatch_4f383f756b76463e97b0".to_owned(),
                _ => needle.to_string(),
            };
            let query = TimelineQuery::new(
                name,
                &text,
                if scenario == "older" { cursor } else { None },
                150,
            );
            let start = Instant::now();
            let mut early = None;
            let page = history
                .page(&repository, &query, budget.clone(), None, |commit| {
                    early = Some((commit.sha, start.elapsed()));
                })
                .await?;
            if let Some((oid, elapsed)) = early {
                ensure!(oid == needle);
                println!(
                    "FIRST {scenario} elapsed_ms={:.3}",
                    elapsed.as_secs_f64() * 1000.
                );
            }
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            let index = history
                .index
                .as_ref()
                .context("Timeline index not available")?;
            println!(
                "TIMELINE {scenario} elapsed_ms={elapsed:.3} rows={} scanned={} complete={} index_bytes={} blocks={}",
                page.commits.len(),
                index.count,
                index.complete,
                index.bytes,
                index.blocks.len()
            );
            match scenario {
                "first" => {
                    ensure!(page.commits.len() == 150 && page.next.is_some());
                    cursor = page.next;
                    first = page.commits.into_iter().map(|entry| entry.sha).collect();
                }
                "older" => ensure!(
                    page.commits.len() == 150
                        && page.commits.iter().all(|entry| !first.contains(&entry.sha))
                ),
                "miss" => ensure!(page.commits.is_empty() && page.next.is_none() && index.complete),
                _ => ensure!(
                    page.commits.iter().any(|entry| entry.sha == needle)
                        && index.complete
                        && index.count == count
                        && page.next.is_none()
                ),
            }
        }
        // Compare a hash independently established by the full traversal
        // with an ordinary, uncached match at a known position.
        let near = env::var("LUMA_TIMELINE_NEAR")?.parse::<Oid>()?;
        let references = history.references.context("No verified reference list")?;
        for (label, target, member) in [
            ("graph", needle, Some((needle, references))),
            ("stream", near, None),
        ] {
            let mut fresh = History::default();
            let query = TimelineQuery::new(name, &target.to_string(), None, 150);
            let (sender, first) = futures::channel::oneshot::channel();
            let started = Instant::now();
            let traversal =
                Box::pin(
                    fresh.page(&repository, &query, budget.clone(), member, move |row| {
                        sender.send(row.sha).expect("Receiver still in scope");
                    }),
                );
            let futures::future::Either::Left((result, remaining)) =
                futures::future::select(first, traversal).await
            else {
                anyhow::bail!("No early match");
            };
            ensure!(result? == target);
            drop(remaining);
            println!(
                "FIRST {label} elapsed_ms={:.3}",
                started.elapsed().as_secs_f64() * 1000.
            );
        }
        drop(history);
        ensure!(budget.load(Ordering::Relaxed) == 0);
        Ok(())
    }
}
