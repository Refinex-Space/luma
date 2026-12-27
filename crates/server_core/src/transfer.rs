use crate::{Endpoint, Entry, FileHandle, Kind};
use anyhow::{Context as _, Result, bail, ensure};
use futures::{Stream, StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

mod journal;
mod selection;
#[cfg(test)]
mod tests;

use journal::Journal;
pub use journal::restore;
pub use selection::Selection;

const BLOCK: usize = 32 * 1024;
const READ_WINDOW: usize = 8;
const MAX_ENTRIES: usize = 250_000;
const TOO_MANY: &str = "Too many transfer entries";
const INTERRUPTED: &str = "Transfer interrupted";
const CHANGED: &str = "The source or destination changed. Scan again.";
const UNSAFE: &str = "Unsafe transfer path";
const COLLISION: &str = "Two names map to the same destination";
const PARTIAL_CHANGED: &str = "The partial file changed. Start a new transfer.";
const VERIFY_FAILED: &str = "Content verification failed";
const PRIVATE_STAGE: &str = "Could not verify private transfer file permissions.";
const DISCONNECTED: &str = "Reconnect both transfer endpoints";
const JOURNAL_FAILED: &str = "Could not save the transfer recovery record";
const PERMISSIONS_UNCONFIRMED: &str =
    "The file was saved. Verify its permissions before continuing.";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Conflict {
    #[default]
    Skip,
    KeepBoth,
    Replace,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub contents_only: bool,
    pub conflict: Conflict,
    pub include_sensitive: bool,
    pub compare: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub id: Uuid,
    pub created: u64,
    pub origin: String,
    pub destination: String,
    #[serde(with = "crate::endpoint::path_serde")]
    pub folder: PathBuf,
    pub roots: Vec<Entry>,
    pub options: Options,
    pub items: Vec<Item>,
    pub bytes: u64,
    pub available: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    parent: Option<usize>,
    pub source: Entry,
    #[serde(with = "crate::endpoint::path_serde")]
    pub target: PathBuf,
    pub existing: Option<Entry>,
    previous_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview_hash: Option<String>,
    pub same: Option<bool>,
    pub conflict: bool,
    pub sensitive: bool,
    pub skip: Option<Skip>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Skip {
    Special,
    Sensitive,
    Exists,
    TypeMismatch,
    Unreadable,
    Excluded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Pending,
    Skipped(Skip),
    Partial,
    Failed,
    Check,
    Written,
    Verified,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResultRow {
    pub outcome: Outcome,
    pub confirmed: u64,
    #[serde(default)]
    pub resumed_at: u64,
    pub digest: Option<String>,
    source_digest: Option<String>,
    temp: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained: Vec<Uuid>,
    identity: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    permissions_unconfirmed: bool,
    #[serde(skip)]
    owned: bool,
    #[serde(skip)]
    pub error: Option<String>,
}

impl ResultRow {
    fn initial(item: &Item) -> Self {
        Self {
            outcome: item.skip.map_or(Outcome::Pending, Outcome::Skipped),
            confirmed: 0,
            resumed_at: 0,
            digest: None,
            source_digest: None,
            temp: None,
            retained: Vec::new(),
            identity: None,
            permissions_unconfirmed: false,
            owned: false,
            error: None,
        }
    }

    pub fn temporary(&self, item: &Item) -> Option<PathBuf> {
        self.temp.map(|nonce| staging_path(item, nonce))
    }

    pub fn retained_temporaries(&self, item: &Item) -> impl Iterator<Item = PathBuf> {
        self.retained.iter().map(|nonce| staging_path(item, *nonce))
    }

    pub fn permissions_unconfirmed(&self) -> bool {
        self.permissions_unconfirmed
    }

    pub fn temporary_count(&self) -> usize {
        self.retained.len() + usize::from(self.temp.is_some())
    }
}

fn staging_path(item: &Item, nonce: Uuid) -> PathBuf {
    item.target
        .with_file_name(format!(".luma-transfer-{nonce}.part"))
}

#[derive(Debug)]
pub struct Batch {
    pub plan: Arc<Plan>,
    pub results: Vec<ResultRow>,
    journal: Option<Journal>,
    pub restored: bool,
}

#[derive(Default)]
pub struct Control {
    request: Arc<AtomicU8>,
    live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    interrupted: tokio::sync::Notify,
    pub discovered: AtomicUsize,
    pub index: AtomicUsize,
    pub confirmed: AtomicU64,
    pub file_confirmed: AtomicU64,
    pub processed: AtomicUsize,
    pub published: AtomicUsize,
    pub verifying: std::sync::atomic::AtomicBool,
}

impl Control {
    pub fn with_liveness(live: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            live: Some(live),
            ..Self::default()
        }
    }

    pub fn pause(&self) {
        self.request.fetch_max(1, Ordering::Relaxed);
        self.interrupted.notify_one();
    }

    pub fn cancel(&self) {
        self.request.store(2, Ordering::Relaxed);
        self.interrupted.notify_one();
    }

    pub async fn interrupted(&self) {
        if !self.stopped() {
            self.interrupted.notified().await;
        }
    }

    pub fn cancelled(&self) -> bool {
        self.request.load(Ordering::Relaxed) == 2 || self.live.as_ref().is_some_and(|live| !live())
    }

    pub fn stopped(&self) -> bool {
        self.request.load(Ordering::Relaxed) != 0 || self.live.as_ref().is_some_and(|live| !live())
    }

    fn check(&self) -> Result<()> {
        ensure!(!self.stopped(), INTERRUPTED);
        Ok(())
    }

    // SFTP OPEN runs in its own task to consume the handle even if the caller goes away.
    fn create_guard(&self) -> impl FnOnce() -> Result<()> + use<> {
        let request = self.request.clone();
        let live = self.live.clone();
        move || {
            ensure!(
                request.load(Ordering::Relaxed) == 0 && live.is_none_or(|live| live()),
                INTERRUPTED
            );
            Ok(())
        }
    }
}

fn validate_path(path: &Path, local: bool) -> Result<()> {
    let absolute = if local {
        path.is_absolute()
    } else {
        path.has_root()
    };
    ensure!(
        absolute && !path.as_os_str().as_encoded_bytes().contains(&0),
        UNSAFE
    );
    for component in path.components() {
        match component {
            Component::Normal(name) => validate_name(name, cfg!(windows) && local)?,
            Component::Prefix(_) => ensure!(local, UNSAFE),
            Component::RootDir => {}
            _ => bail!(UNSAFE),
        }
    }
    Ok(())
}

pub(crate) fn validate_name(name: &OsStr, windows: bool) -> Result<()> {
    let mut components = Path::new(name).components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(part)) if part == name)
            && components.next().is_none()
            && !name.as_encoded_bytes().contains(&0),
        UNSAFE
    );
    if windows {
        let value = name.to_str().context(UNSAFE)?;
        let stem = value
            .split('.')
            .next()
            .context(UNSAFE)?
            .trim_end()
            .to_ascii_uppercase();
        let reserved = ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|number| {
                number.chars().count() == 1 && "0123456789¹²³".contains(number)
            })
        });
        ensure!(
            !reserved
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !value.ends_with([' ', '.'])
                && !value.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
                && !value.chars().any(char::is_control),
            UNSAFE
        );
    }
    Ok(())
}

fn path_key(path: &Path, local: bool) -> OsString {
    if local && let Some(text) = path.to_str() {
        text.nfc()
            .flat_map(char::to_lowercase)
            .collect::<String>()
            .into()
    } else {
        path.as_os_str().to_owned()
    }
}

fn alternate(target: &Path, index: usize) -> Result<PathBuf> {
    let mut name = target.file_stem().context(UNSAFE)?.to_owned();
    name.push(format!(" ({index})"));
    if let Some(extension) = target.extension() {
        name.push(".");
        name.push(extension);
    }
    Ok(target.with_file_name(name))
}

async fn current(endpoint: &Endpoint, path: &Path) -> Result<Entry> {
    endpoint.stat(path).await?.context(CHANGED)
}

async fn require_directory(endpoint: &Endpoint, path: &Path) -> Result<()> {
    ensure!(
        current(endpoint, path).await?.kind == Kind::Directory,
        UNSAFE
    );
    Ok(())
}

fn identities(source: &Endpoint, destination: &Endpoint) -> Result<()> {
    ensure!(source.active() && destination.active(), DISCONNECTED);
    Ok(())
}

fn ordered_blocks<F: Future<Output = Result<Vec<u8>>>>(
    start: u64,
    end: u64,
    local: bool,
    control: &Control,
    read: impl Fn(u64, usize) -> F + Copy,
) -> impl Stream<Item = Result<Vec<u8>>> {
    let requests = stream::iter((start..end).step_by(BLOCK)).map(move |offset| async move {
        let length = (end - offset).min(BLOCK as u64) as usize;
        control.check()?;
        let mut bytes = read(offset, length).await?;
        control.check()?;
        ensure!(!bytes.is_empty() && bytes.len() <= length, CHANGED);
        // A short response must not leave a gap before the next scheduled offset.
        while bytes.len() < length {
            let remaining = length - bytes.len();
            let more = read(offset + bytes.len() as u64, remaining).await?;
            control.check()?;
            ensure!(!more.is_empty() && more.len() <= remaining, CHANGED);
            bytes.extend(more);
        }
        Ok(bytes)
    });
    if local {
        requests.then(std::convert::identity).left_stream()
    } else {
        requests.buffered(READ_WINDOW).right_stream()
    }
}

fn blocks(
    handle: &FileHandle,
    start: u64,
    end: u64,
    control: &Control,
) -> impl Stream<Item = Result<Vec<u8>>> {
    ordered_blocks(start, end, handle.is_local(), control, |offset, size| {
        handle.read_at(offset, size)
    })
}

async fn prefix(handle: &FileHandle, size: u64, control: &Control) -> Result<Sha256> {
    let mut digest = Sha256::new();
    let mut blocks = std::pin::pin!(blocks(handle, 0, size, control));
    while let Some(block) = blocks.next().await {
        digest.update(block?);
    }
    Ok(digest)
}

async fn hash(endpoint: &Endpoint, entry: &Entry, control: &Control) -> Result<String> {
    hash_file(endpoint, entry, control, None).await
}

async fn hash_file(
    endpoint: &Endpoint,
    entry: &Entry,
    control: &Control,
    stage: Option<&ResultRow>,
) -> Result<String> {
    ensure!(entry.kind == Kind::File, UNSAFE);
    let handle = endpoint.open_read(&entry.path).await?;
    if let Some(identity) = stage.and_then(|row| row.identity) {
        ensure!(Some(identity) == handle.identity().await?, PARTIAL_CHANGED);
    }
    let digest = prefix(&handle, entry.size, control).await?;
    ensure!(handle.read_at(entry.size, 1).await?.is_empty(), CHANGED);
    handle.close().await?;
    ensure!(current(endpoint, &entry.path).await? == *entry, CHANGED);
    Ok(hex::encode(digest.finalize()))
}

async fn children(
    source: &Endpoint,
    directory: &Path,
    limit: usize,
    control: &Control,
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut overflow = false;
    source
        .list_batches(directory, |batch| {
            overflow = batch.len() > limit.saturating_sub(entries.len());
            if overflow || control.stopped() {
                return false;
            }
            entries.extend(batch);
            true
        })
        .await?;
    control.check()?;
    ensure!(!overflow, TOO_MANY);
    ensure!(
        entries
            .iter()
            .all(|entry| entry.path.parent() == Some(directory)),
        UNSAFE
    );
    Ok(entries)
}

impl Plan {
    pub async fn scan(
        source: &Endpoint,
        roots: Vec<Entry>,
        destination: &Endpoint,
        folder: PathBuf,
        options: Options,
        control: &Control,
    ) -> Result<Self> {
        identities(source, destination)?;
        validate_path(&folder, destination.is_local())?;
        require_directory(destination, &folder).await?;
        ensure!(!roots.is_empty() && roots.len() <= MAX_ENTRIES, UNSAFE);
        let mut pending: VecDeque<(Option<usize>, Entry)> = VecDeque::new();
        for root in &roots {
            validate_path(&root.path, source.is_local())?;
            ensure!(current(source, &root.path).await? == *root, CHANGED);
            if source.id() == destination.id() && root.kind == Kind::Directory {
                ensure!(
                    !destination
                        .canonical(&folder)
                        .await?
                        .starts_with(source.canonical(&root.path).await?),
                    UNSAFE
                );
            }
            if options.contents_only {
                ensure!(roots.len() == 1 && root.kind == Kind::Directory, UNSAFE);
                ensure!(
                    !crate::policy::is_staging_path(&root.path)
                        && (!crate::policy::private_path(&root.path) || options.include_sensitive),
                    UNSAFE
                );
                for entry in children(source, &root.path, MAX_ENTRIES, control).await? {
                    pending.push_back((None, entry));
                }
            } else {
                pending.push_back((None, root.clone()));
            }
        }

        let mut reserved = HashSet::new();
        let mut items: Vec<Item> = Vec::new();
        let mut bytes = 0_u64;
        while let Some((parent, entry)) = pending.pop_front() {
            control.check()?;
            identities(source, destination)?;
            ensure!(items.len() + pending.len() < MAX_ENTRIES, TOO_MANY);
            validate_path(&entry.path, source.is_local())?;
            let (directory, exists) = match parent {
                Some(index) => {
                    let item = items.get(index).context(UNSAFE)?;
                    (&item.target, item.existing.is_some())
                }
                None => (&folder, true),
            };
            let mut target = directory.join(entry.path.file_name().context(UNSAFE)?);
            validate_path(&target, destination.is_local())?;
            let mut key = path_key(&target, destination.is_local());
            let staging = crate::policy::is_staging_path(&entry.path)
                || crate::policy::is_staging_path(&target);
            let sensitive = !staging
                && (crate::policy::private_path(&entry.path)
                    || crate::policy::private_path(&target));
            let mut skip = if !matches!(entry.kind, Kind::File | Kind::Directory) || staging {
                Some(Skip::Special)
            } else if sensitive && !options.include_sensitive {
                Some(Skip::Sensitive)
            } else {
                None
            };
            let mut existing = if exists && skip.is_none() {
                match destination.stat(&target).await {
                    Ok(entry) => entry,
                    Err(error)
                        if destination.active() && error.to_string() == "Permission denied." =>
                    {
                        skip = Some(Skip::Unreadable);
                        None
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let conflict = existing.is_some() || reserved.contains(&key);
            if conflict && skip.is_none() && options.conflict == Conflict::KeepBoth {
                let original = target;
                let mut index = 1;
                loop {
                    control.check()?;
                    target = alternate(&original, index)?;
                    key = path_key(&target, destination.is_local());
                    if !reserved.contains(&key) && destination.stat(&target).await?.is_none() {
                        existing = None;
                        break;
                    }
                    index += 1;
                    ensure!(index <= 10_000, COLLISION);
                }
            }
            ensure!(reserved.insert(key), COLLISION);
            let mut previous_hash = None;
            let mut preview_hash = None;
            let mut same = None;
            if skip.is_none() {
                let comparison = async {
                    if let Some(old) = &existing {
                        if old.kind != entry.kind {
                            skip = Some(Skip::TypeMismatch);
                            return Ok::<(), anyhow::Error>(());
                        }
                        if old.kind == Kind::File {
                            let identical_path = source.id() == destination.id()
                                && source.canonical(&entry.path).await?
                                    == destination.canonical(&target).await?;
                            if options.conflict == Conflict::Replace && !identical_path {
                                previous_hash = Some(hash(destination, old, control).await?);
                            } else {
                                skip = Some(Skip::Exists);
                            }
                        }
                    }
                    if options.compare && entry.kind == Kind::File {
                        let source_hash = hash(source, &entry, control).await?;
                        if let Some(old) = &existing {
                            let identical = if old.size != entry.size {
                                false
                            } else if let Some(old_hash) = previous_hash.as_ref() {
                                source_hash == *old_hash
                            } else {
                                source_hash == hash(destination, old, control).await?
                            };
                            same = Some(identical);
                            if identical {
                                skip = Some(Skip::Exists);
                            }
                        }
                        preview_hash = Some(source_hash);
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = comparison {
                    if source.active()
                        && destination.active()
                        && error.to_string() == "Permission denied."
                    {
                        skip = Some(Skip::Unreadable);
                    } else {
                        return Err(error);
                    }
                }
            }
            if skip.is_none() && entry.kind == Kind::Directory {
                let limit = MAX_ENTRIES - pending.len() - items.len() - 1;
                match children(source, &entry.path, limit, control).await {
                    Ok(children) => {
                        pending
                            .extend(children.into_iter().map(|child| (Some(items.len()), child)));
                    }
                    Err(error) if source.active() && error.to_string() == "Permission denied." => {
                        skip = Some(Skip::Unreadable)
                    }
                    Err(error) => return Err(error),
                }
            }
            if skip.is_none() && entry.kind == Kind::File {
                bytes = bytes
                    .checked_add(entry.size)
                    .context("Transfer size overflow")?;
            }
            items.push(Item {
                parent,
                source: entry,
                target,
                existing,
                previous_hash,
                preview_hash,
                conflict,
                same,
                sensitive,
                skip,
            });
            control.discovered.store(items.len(), Ordering::Relaxed);
        }
        let available = destination.available_space(&folder).await?;
        Ok(Self {
            id: Uuid::new_v4(),
            created: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            origin: source.id().to_owned(),
            destination: destination.id().to_owned(),
            folder,
            roots,
            options,
            items,
            bytes,
            available,
        })
    }
}

impl Batch {
    pub fn new(plan: Arc<Plan>) -> Self {
        let results = plan.items.iter().map(ResultRow::initial).collect();
        Self {
            plan,
            results,
            journal: None,
            restored: false,
        }
    }

    pub fn confirmed(&self) -> u64 {
        self.results.iter().map(|row| row.confirmed).sum()
    }

    pub async fn forget(self) -> Result<()> {
        if let Some(journal) = self.journal {
            journal.forget().await.context(JOURNAL_FAILED)?;
        }
        Ok(())
    }

    fn bind(&self, source: &Endpoint, destination: &Endpoint) -> Result<()> {
        identities(source, destination)?;
        ensure!(
            source.id() == self.plan.origin && destination.id() == self.plan.destination,
            DISCONNECTED
        );
        Ok(())
    }

    pub async fn run(
        &mut self,
        source: &Endpoint,
        destination: &Endpoint,
        recovery: Option<&Path>,
        control: &Control,
    ) -> Result<()> {
        self.execute(source, destination, recovery, control, false)
            .await
    }

    pub async fn retry_failed(
        &mut self,
        source: &Endpoint,
        destination: &Endpoint,
        recovery: Option<&Path>,
        control: &Control,
    ) -> Result<()> {
        self.execute(source, destination, recovery, control, true)
            .await
    }

    async fn execute(
        &mut self,
        source: &Endpoint,
        destination: &Endpoint,
        recovery: Option<&Path>,
        control: &Control,
        failures_only: bool,
    ) -> Result<()> {
        self.bind(source, destination)?;
        if self.journal.is_none()
            && let Some(directory) = recovery
        {
            self.journal = Some(
                Journal::create(directory, self.plan.clone())
                    .await
                    .context(JOURNAL_FAILED)?,
            );
        }
        require_directory(destination, &self.plan.folder).await?;
        control.confirmed.store(self.confirmed(), Ordering::Relaxed);
        self.restored = false;
        for (index, item) in self.plan.items.iter().enumerate() {
            control.processed.store(index, Ordering::Relaxed);
            if control.stopped() {
                break;
            }
            self.bind(source, destination)?;
            let parent_ready = item.parent.is_none_or(|parent| {
                self.results
                    .get(parent)
                    .is_some_and(|row| row.outcome == Outcome::Written)
            });
            let row = self.results.get_mut(index).context(UNSAFE)?;
            if !matches!(
                row.outcome,
                Outcome::Pending | Outcome::Partial | Outcome::Failed
            ) {
                continue;
            }
            if failures_only && row.outcome != Outcome::Failed {
                continue;
            }
            control.index.store(index, Ordering::Relaxed);
            control
                .file_confirmed
                .store(row.confirmed, Ordering::Relaxed);
            control.verifying.store(false, Ordering::Relaxed);
            row.error = None;
            let mut copy = CopyItem {
                source,
                destination,
                item,
                index,
                row,
                control,
                journal: self.journal.as_ref(),
            };
            let result = if parent_ready {
                copy.transfer().await
            } else {
                Err(anyhow::anyhow!("The parent folder was not transferred"))
            };

            if let Err(error) = result {
                if copy.row.outcome != Outcome::Check {
                    if control.stopped() {
                        copy.row.outcome = if copy.row.temp.is_some() {
                            Outcome::Partial
                        } else {
                            Outcome::Pending
                        };
                    } else {
                        copy.row.outcome = Outcome::Failed;
                    }
                }
                let message = error.to_string();
                if message != INTERRUPTED {
                    copy.row.error = Some(message);
                }
            }
            copy.record().await?;
            control.processed.store(index + 1, Ordering::Relaxed);
        }
        if control.cancelled() {
            self.cancel(Some(destination)).await?;
        }
        Ok(())
    }

    pub async fn cancel(&mut self, destination: Option<&Endpoint>) -> Result<()> {
        for (index, (item, row)) in self.plan.items.iter().zip(&mut self.results).enumerate() {
            if !matches!(
                row.outcome,
                Outcome::Pending | Outcome::Partial | Outcome::Failed
            ) {
                continue;
            }
            row.outcome = Outcome::Cancelled;
            if row.owned
                && row.identity.is_some()
                && let Some(endpoint) = destination
                && endpoint.id() == self.plan.destination
                && endpoint.active()
                && let Some(temporary) = row.temporary(item)
            {
                match clean_partial(endpoint, &temporary, row).await {
                    Ok(()) => row.temp = None,
                    Err(error) => row.error = Some(error.to_string()),
                }
            }
            if let Some(journal) = &self.journal {
                journal.record(index, row).await.context(JOURNAL_FAILED)?;
            }
        }
        Ok(())
    }

    // Reconciliation is deliberately read-only even if the target is missing.
    pub async fn reconcile(&mut self, destination: &Endpoint, control: &Control) -> Result<()> {
        ensure!(
            destination.id() == self.plan.destination && destination.active(),
            DISCONNECTED
        );
        for (index, (item, row)) in self.plan.items.iter().zip(&mut self.results).enumerate() {
            if row.outcome != Outcome::Check {
                continue;
            }
            control.check()?;
            control.index.store(index, Ordering::Relaxed);
            let result = async {
                let target = destination.stat(&item.target).await?;
                if item.source.kind == Kind::Directory {
                    ensure!(
                        target.is_some_and(|entry| entry.kind == Kind::Directory),
                        CHANGED
                    );
                    row.outcome = Outcome::Written;
                } else {
                    let temporary = row.temporary(item).context(PARTIAL_CHANGED)?;
                    if let Some(partial) = destination.stat(&temporary).await? {
                        ensure!(
                            target == item.existing
                                && partial.size == row.confirmed
                                && Some(
                                    hash_file(destination, &partial, control, Some(row)).await?
                                ) == row.digest,
                            CHANGED
                        );
                        // A retry still requires a new user action and a fresh target comparison.
                        row.outcome = Outcome::Failed;
                    } else {
                        let entry = target.context(CHANGED)?;
                        ensure!(
                            entry.size == item.source.size
                                && Some(hash(destination, &entry, control).await?) == row.digest,
                            VERIFY_FAILED
                        );
                        row.temp = None;
                        row.outcome = Outcome::Verified;
                        row.permissions_unconfirmed = item
                            .existing
                            .as_ref()
                            .and_then(|entry| entry.mode)
                            .is_some_and(|mode| entry.mode != Some(mode));
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            row.error = result.err().map(|error| error.to_string()).or_else(|| {
                row.permissions_unconfirmed
                    .then(|| PERMISSIONS_UNCONFIRMED.into())
            });
            if let Some(journal) = &self.journal {
                journal.record(index, row).await.context(JOURNAL_FAILED)?;
            }
        }
        Ok(())
    }

    pub fn manifest(&self) -> Result<Vec<u8>> {
        let rows: Vec<_> = self
            .plan
            .items
            .iter()
            .zip(&self.results)
            .enumerate()
            .map(|(index, (item, row))| {
                serde_json::json!({
                    "index":index,
                    "name":item.target.file_name().map(|name| name.to_str().map(str::to_owned).unwrap_or_else(|| format!("{name:?}"))),
                    "kind":item.source.kind,
                    "bytes":item.source.size,
                    "confirmed":row.confirmed,
                    "resumed_at":row.resumed_at,
                    "bytes_since_resume":row.confirmed.saturating_sub(row.resumed_at),
                    "outcome":row.outcome,
                    "sha256":row.digest,
                    "permissions_unconfirmed":row.permissions_unconfirmed,
                    "temporary_files":row.retained.iter().chain(&row.temp)
                        .map(|nonce| format!(".luma-transfer-{nonce}.part"))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(serde_json::to_vec_pretty(&serde_json::json!({
            "id":self.plan.id,
            "created":self.plan.created,
            "source":hex::encode(Sha256::digest(self.plan.origin.as_bytes())),
            "destination":hex::encode(Sha256::digest(self.plan.destination.as_bytes())),
            "items":rows,
        }))?)
    }
}

async fn clean_partial(endpoint: &Endpoint, temporary: &Path, row: &ResultRow) -> Result<()> {
    ensure!(row.owned && row.identity.is_some(), PARTIAL_CHANGED);
    let Some(entry) = endpoint.stat(temporary).await? else {
        return Ok(());
    };
    ensure!(
        entry.kind == Kind::File
            && entry.size == row.confirmed
            && Some(hash_file(endpoint, &entry, &Control::default(), Some(row)).await?)
                == row.digest,
        PARTIAL_CHANGED
    );
    endpoint.remove(temporary, false).await
}

struct CopyItem<'a> {
    source: &'a Endpoint,
    destination: &'a Endpoint,
    item: &'a Item,
    index: usize,
    row: &'a mut ResultRow,
    control: &'a Control,
    journal: Option<&'a Journal>,
}

enum CopyPhase {
    RetainedPrefix(u64),
    Source,
}

impl CopyItem<'_> {
    async fn record(&self) -> Result<()> {
        if let Some(journal) = self.journal {
            journal
                .record(self.index, self.row)
                .await
                .context(JOURNAL_FAILED)?;
        }
        Ok(())
    }

    async fn check_target(&self) -> Result<()> {
        let item = self.item;
        ensure!(
            self.destination.stat(&item.target).await? == item.existing,
            CHANGED
        );
        if let Some(existing) = &item.existing
            && item.source.kind == Kind::File
        {
            ensure!(
                existing.kind == Kind::File && existing.mode.is_none_or(|mode| mode <= 0o777),
                CHANGED
            );
            let digest = hash(self.destination, existing, self.control).await?;
            ensure!(Some(digest) == item.previous_hash, CHANGED);
        }
        Ok(())
    }

    async fn transfer(&mut self) -> Result<()> {
        let item = self.item;
        ensure!(
            !crate::policy::is_staging_path(&item.source.path)
                && !crate::policy::is_staging_path(&item.target),
            UNSAFE
        );
        ensure!(
            current(self.source, &item.source.path).await? == item.source,
            CHANGED
        );
        require_directory(self.destination, item.target.parent().context(UNSAFE)?).await?;
        self.control.check()?;
        if item.source.kind == Kind::Directory {
            if item.existing.is_some() {
                require_directory(self.destination, &item.target).await?;
            } else {
                self.publish(None).await?;
            }
            self.row.outcome = Outcome::Written;
            return Ok(());
        }
        ensure!(item.source.kind == Kind::File, UNSAFE);
        ensure!(
            self.destination.stat(&item.target).await? == item.existing,
            CHANGED
        );
        // SFTP v3 only reports second-resolution timestamps. Fingerprint the
        // entire version before writing so a changed suffix cannot be resumed.
        self.control.verifying.store(true, Ordering::Relaxed);
        let source_digest = hash(self.source, &item.source, self.control).await?;
        ensure!(
            item.preview_hash
                .as_ref()
                .is_none_or(|preview| *preview == source_digest),
            CHANGED
        );
        if self.row.temp.is_some() {
            ensure!(
                self.row.source_digest.as_ref() == Some(&source_digest),
                CHANGED
            );
        }
        self.row.source_digest = Some(source_digest);
        let input = self.source.open_read(&item.source.path).await?;
        let (temporary, mut digest, output) = self.open_staging(&input).await?;
        self.control.verifying.store(false, Ordering::Relaxed);
        self.copy_blocks(&input, &output, &mut digest, CopyPhase::Source)
            .await?;
        self.check_write()?;
        output.sync().await?;
        self.control.check()?;
        ensure!(
            input.read_at(item.source.size, 1).await?.is_empty(),
            CHANGED
        );
        input.close().await?;
        self.control.check()?;
        self.control.verifying.store(true, Ordering::Relaxed);
        let staged = current(self.destination, &temporary).await?;
        ensure!(
            staged.kind == Kind::File && staged.size == item.source.size,
            VERIFY_FAILED
        );
        ensure!(
            staged.mode == Some(0o600) || cfg!(windows) && self.destination.is_local(),
            PRIVATE_STAGE
        );
        let expected = hex::encode(digest.finalize());
        ensure!(
            hash_file(self.destination, &staged, self.control, Some(self.row)).await? == expected
                && self.row.source_digest.as_ref() == Some(&expected),
            VERIFY_FAILED
        );
        if let Some(previous) = &item.existing {
            ensure!(
                previous.uid == staged.uid && previous.gid == staged.gid,
                "File ownership would change. Keep both files."
            );
        }
        let mode = item
            .existing
            .as_ref()
            .and_then(|entry| entry.mode)
            .filter(|mode| Some(*mode) != staged.mode);
        let restore_mode = if let Some(mode) = mode {
            // Probe handle-based permissions while the stage is still private.
            if !self.destination.is_local() {
                self.check_write()?;
                output.chmod(0o600).await?;
            }
            Some((output, mode))
        } else {
            output.close().await?;
            None
        };
        self.publish(Some(&staged)).await?;
        if let Some((output, mode)) = restore_mode {
            // Only the original handle can safely restore permissions. A failed
            // rename must never leave a shared unpublished draft behind.
            self.check_write()?;
            let mut published = Entry {
                path: item.target.clone(),
                ..staged
            };
            ensure!(
                current(self.destination, &item.target).await? == published
                    && hash_file(self.destination, &published, self.control, Some(self.row))
                        .await?
                        == expected,
                VERIFY_FAILED
            );
            let restored = async {
                self.check_write()?;
                output.chmod(mode).await?;
                published.mode = Some(mode);
                ensure!(
                    current(self.destination, &item.target).await? == published,
                    CHANGED
                );
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let closed = output.close().await;
            if restored.is_err() || closed.is_err() {
                self.row.permissions_unconfirmed = true;
                self.row.error = Some(PERMISSIONS_UNCONFIRMED.into());
            }
        }
        self.row.temp = None;
        self.row.outcome = Outcome::Verified;
        Ok(())
    }

    async fn publish(&mut self, stage: Option<&Entry>) -> Result<()> {
        self.check_target().await?;
        self.check_write()?;
        self.row.outcome = Outcome::Check;
        self.record().await?;
        let item = self.item;
        let mut dispatched = false;
        let before_send = || {
            self.check_write()?;
            dispatched = true;
            Ok(())
        };
        let result = async {
            self.check_write()?;
            if let Some(stage) = stage {
                ensure!(
                    current(self.source, &item.source.path).await? == item.source,
                    CHANGED
                );
                ensure!(
                    self.destination.stat(&item.target).await? == item.existing,
                    CHANGED
                );
                ensure!(
                    current(self.destination, &stage.path).await? == *stage,
                    CHANGED
                );
                self.destination
                    .transfer_rename(
                        &stage.path,
                        &item.target,
                        item.existing.is_some(),
                        before_send,
                    )
                    .await
            } else {
                self.destination
                    .transfer_mkdir(&item.target, before_send)
                    .await
            }
        }
        .await;
        // A stopped request that never reached dispatch can be retried. After
        // dispatch only read-only reconciliation can rule out a lost reply.
        if result.is_err() && !dispatched {
            self.row.outcome = Outcome::Failed;
            self.record().await?;
        }
        result?;
        self.control.published.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn check_write(&self) -> Result<()> {
        self.control.check()?;
        identities(self.source, self.destination)
    }

    async fn copy_blocks(
        &mut self,
        input: &FileHandle,
        output: &FileHandle,
        digest: &mut Sha256,
        phase: CopyPhase,
    ) -> Result<()> {
        let (mut offset, end) = match phase {
            CopyPhase::Source => (self.row.confirmed, self.item.source.size),
            CopyPhase::RetainedPrefix(size) => (0, size),
        };
        let mut checkpoint = Instant::now();
        let mut saved = offset;
        let mut blocks = std::pin::pin!(blocks(input, offset, end, self.control));
        while let Some(block) = blocks.next().await {
            for chunk in block?.chunks(output.write_size()) {
                self.check_write()?;
                output.write_at(offset, chunk).await?;
                offset += chunk.len() as u64;
                digest.update(chunk);
                if matches!(phase, CopyPhase::Source) {
                    self.row.confirmed = offset;
                    self.control.file_confirmed.store(offset, Ordering::Relaxed);
                    self.control
                        .confirmed
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    self.row.digest = Some(hex::encode(digest.clone().finalize()));
                    if offset - saved >= 8 * 1024 * 1024
                        || checkpoint.elapsed() >= Duration::from_secs(2)
                    {
                        self.record().await?;
                        saved = offset;
                        checkpoint = Instant::now();
                    }
                }
            }
        }
        Ok(())
    }

    async fn create_staging(&mut self) -> Result<(Uuid, PathBuf, FileHandle)> {
        let nonce = Uuid::new_v4();
        let path = staging_path(self.item, nonce);
        self.check_write()?;
        let output = match self
            .destination
            .create_staging(&path, self.control.create_guard())
            .await
        {
            Ok(output) => output,
            Err(error) => {
                // OPEN can succeed before a failed reply or FSTAT. Never adopt
                // such a path for resume, even if it appears to be empty.
                if error.to_string() != INTERRUPTED
                    && !matches!(self.destination.stat(&path).await, Ok(None))
                {
                    self.row.retained.push(nonce);
                }
                return Err(error);
            }
        };
        if self.row.temp.is_some() {
            // Until every copied byte is acknowledged, the previous checkpoint
            // remains the only resumable prefix. Keep both paths across crashes.
            self.row.retained.push(nonce);
        } else {
            self.row.temp = Some(nonce);
            self.row.outcome = Outcome::Partial;
            self.row.digest = Some(hex::encode(Sha256::digest([])));
            self.row.identity = output.identity().await?;
            self.row.owned = self.row.identity.is_some();
        }
        self.record().await?;
        if !self.destination.is_local() {
            let empty = current(self.destination, &path).await?;
            ensure!(
                empty.kind == Kind::File && empty.size == 0 && empty.mode == Some(0o600),
                PRIVATE_STAGE
            );
        }
        Ok((nonce, path, output))
    }

    async fn copy_verified_prefix(
        &mut self,
        staged: &Entry,
        expected: &str,
    ) -> Result<(PathBuf, FileHandle)> {
        let input = self.destination.open_read(&staged.path).await?;
        let (nonce, path, output) = self.create_staging().await?;
        let mut digest = Sha256::new();
        self.copy_blocks(
            &input,
            &output,
            &mut digest,
            CopyPhase::RetainedPrefix(staged.size),
        )
        .await?;
        self.check_write()?;
        ensure!(
            hex::encode(digest.finalize()) == expected
                && input.read_at(staged.size, 1).await?.is_empty()
                && current(self.destination, &staged.path).await? == *staged,
            PARTIAL_CHANGED
        );
        input.close().await?;
        self.check_write()?;
        output.sync().await?;
        let previous = self.row.temp.replace(nonce).context(PARTIAL_CHANGED)?;
        *self.row.retained.last_mut().context(PARTIAL_CHANGED)? = previous;
        self.row.owned = false;
        Ok((path, output))
    }

    async fn open_staging(&mut self, input: &FileHandle) -> Result<(PathBuf, Sha256, FileHandle)> {
        if let Some(path) = self.row.temporary(self.item) {
            let staged = current(self.destination, &path).await?;
            ensure!(
                staged.kind == Kind::File
                    && staged.size >= self.row.confirmed
                    && staged.size <= self.item.source.size,
                PARTIAL_CHANGED
            );
            let confirmed = prefix(input, self.row.confirmed, self.control).await?;
            ensure!(
                Some(hex::encode(confirmed.clone().finalize())) == self.row.digest,
                PARTIAL_CHANGED
            );
            // A write may have reached the server after our last durable checkpoint.
            // Admit those bytes only after comparing the entire prefix on both ends.
            let digest = if staged.size == self.row.confirmed {
                confirmed
            } else {
                prefix(input, staged.size, self.control).await?
            };
            let expected = hex::encode(digest.clone().finalize());
            ensure!(
                hash_file(self.destination, &staged, self.control, Some(self.row)).await?
                    == expected,
                PARTIAL_CHANGED
            );
            let (path, handle) = if let Some(identity) = self.row.identity {
                ensure!(self.destination.is_local(), PARTIAL_CHANGED);
                ensure!(staged.mode == Some(0o600), PRIVATE_STAGE);
                self.check_write()?;
                let handle = self.destination.open_write(&path, true).await?;
                ensure!(handle.identity().await? == Some(identity), PARTIAL_CHANGED);
                ensure!(
                    current(self.destination, &path).await? == staged,
                    PARTIAL_CHANGED
                );
                (path, handle)
            } else {
                self.copy_verified_prefix(&staged, &expected).await?
            };
            self.control
                .confirmed
                .fetch_add(staged.size - self.row.confirmed, Ordering::Relaxed);
            self.row.confirmed = staged.size;
            self.row.resumed_at = staged.size;
            self.control
                .file_confirmed
                .store(staged.size, Ordering::Relaxed);
            self.row.digest = Some(expected);
            self.row.outcome = Outcome::Partial;
            self.record().await?;
            Ok((path, digest, handle))
        } else {
            let (_, path, handle) = self.create_staging().await?;
            Ok((path, Sha256::new(), handle))
        }
    }
}
