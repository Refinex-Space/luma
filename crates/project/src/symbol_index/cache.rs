use super::{FileSymbols, IndexedFile};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
};
use tempfile::{NamedTempFile, TempPath};

const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const VERSION: u32 = 7;
const SHARD_THRESHOLD: usize = 256;
const SHARD_COUNT: usize = 32;
const FOOTER_SIZE: usize = 21;
const HASH_SIZE: usize = 64;
const PROOF_SIZE: usize = HASH_SIZE * 2 + 1;
type Version = (u32, Option<std::time::SystemTime>);
type Directory = (Version, Vec<(String, u64, String)>);

// All pending records in a shard refer to one open file, even if another
// window atomically replaces it while this root is still loading.
pub(super) struct StoredFile {
    file: Arc<Mutex<fs::File>>,
    offset: u64,
    size: usize,
    checksum: String,
}

impl StoredFile {
    pub(super) fn decode(self) -> Option<Arc<FileSymbols>> {
        let read = || -> Result<_> {
            let mut bytes = vec![0; self.size];
            {
                let mut file = self.file.lock();
                file.seek(SeekFrom::Start(self.offset))?;
                file.read_exact(&mut bytes)?;
            }
            ensure!(digest(&bytes) == self.checksum, "cache record changed");
            Ok(Arc::new(serde_json::from_slice(&bytes)?))
        };
        match read() {
            Ok(data) => Some(data),
            Err(error) => {
                log::warn!("Rebuilding unreadable symbol cache entry: {error}");
                None
            }
        }
    }
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn matches_text(expected: &str, text: &language::BufferSnapshot) -> bool {
    let mut digest = Sha256::new();
    for chunk in text.as_rope().chunks() {
        digest.update(chunk.as_bytes());
    }
    format!("{:x}", digest.finalize()) == expected
}

pub(super) fn path(base: &Path, root: &Path) -> PathBuf {
    let mut hash = Sha256::new();
    // The platform cache is shared across profiles. Neither a worktree ID
    // (process-local) nor a project basename uniquely identifies these files.
    hash.update(paths::data_dir().as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(root.as_os_str().as_encoded_bytes());
    base.join(format!("{:x}.jsonl", hash.finalize()))
}

fn version() -> Version {
    let built = std::env::current_exe()
        .and_then(fs::metadata)
        .and_then(|metadata| metadata.modified())
        .ok();
    (VERSION, built)
}

fn shard(name: &str) -> usize {
    usize::from(Sha256::digest(name.as_bytes())[0]) % SHARD_COUNT
}

fn paths(path: &Path) -> impl Iterator<Item = (Option<usize>, PathBuf)> {
    std::iter::once((None, path.to_owned())).chain((0..SHARD_COUNT).map(move |index| {
        (
            Some(index),
            path.with_extension(format!("{index:02}.jsonl")),
        )
    }))
}

fn directory(path: &Path) -> Result<&Path> {
    let parent = path.parent().context("missing symbol index directory")?;
    let metadata = parent.symlink_metadata()?;
    ensure!(metadata.is_dir(), "invalid symbol index directory");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "linked symbol index directory"
        );
    }
    Ok(parent)
}

fn open(path: &Path) -> Result<Option<(fs::File, u64)>> {
    match path.symlink_metadata() {
        Ok(metadata) => ensure!(metadata.is_file(), "invalid symbol cache file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular symbol cache file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(metadata.nlink() == 1, "linked symbol cache file");
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and the output buffer is writable.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0
                && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && info.nNumberOfLinks == 1,
            "linked symbol cache file"
        );
    }
    Ok(Some((file, metadata.len())))
}

struct Footer {
    data_size: u64,
    directory_size: usize,
    fingerprint: String,
    checksum: String,
}

impl Footer {
    fn read(file: &mut fs::File, size: u64) -> Result<Self> {
        ensure!(
            ((FOOTER_SIZE + PROOF_SIZE) as u64..=MAX_CACHE_BYTES).contains(&size),
            "invalid cache size"
        );
        let mut footer = [0; FOOTER_SIZE];
        let end = size - FOOTER_SIZE as u64;
        file.seek(SeekFrom::Start(end))?;
        file.read_exact(&mut footer)?;
        let length = std::str::from_utf8(&footer)?.trim().parse::<u64>()?;
        ensure!(length <= end - PROOF_SIZE as u64, "invalid directory size");
        let data_size = end - length - PROOF_SIZE as u64;
        let mut proof = [0; PROOF_SIZE];
        file.seek(SeekFrom::Start(data_size))?;
        file.read_exact(&mut proof)?;
        let (fingerprint, checksum) = std::str::from_utf8(&proof)?
            .trim_end()
            .split_at_checked(HASH_SIZE)
            .context("invalid cache proof")?;
        ensure!(checksum.len() == HASH_SIZE, "invalid directory checksum");
        Ok(Self {
            data_size,
            directory_size: usize::try_from(length)?,
            fingerprint: fingerprint.to_owned(),
            checksum: checksum.to_owned(),
        })
    }
}

fn read_shard(
    mut file: fs::File,
    size: u64,
    index: Option<usize>,
    revision: Version,
    remaining: &mut u64,
) -> Result<HashMap<String, StoredFile>> {
    ensure!(size <= *remaining, "symbol cache exceeds root budget");
    // Charge directory reads immediately, but reserve record bytes only
    // after validating the directory. A damaged length can describe a
    // sparse file larger than all the healthy shards combined.
    *remaining -= size.min((FOOTER_SIZE + PROOF_SIZE) as u64);
    let footer = Footer::read(&mut file, size)?;
    *remaining -= footer.directory_size as u64;
    let mut bytes = vec![0; footer.directory_size];
    file.read_exact(&mut bytes)?;
    ensure!(digest(&bytes) == footer.checksum, "cache directory changed");
    let (stored_version, directory): Directory = serde_json::from_slice(&bytes)?;
    ensure!(stored_version == revision, "incompatible symbol cache");
    let file = Arc::new(Mutex::new(file));
    let mut entries = HashMap::default();
    let mut offset = 0;
    for (name, size, checksum) in directory {
        // Lengths, never arbitrary offsets, bound the decoded byte budget
        // even when a corrupt directory repeats the same record.
        ensure!(
            size > 0 && size <= footer.data_size - offset,
            "invalid cache entry length"
        );
        ensure!(
            index.is_none_or(|index| shard(&name) == index),
            "wrong shard"
        );
        let stored = StoredFile {
            file: file.clone(),
            offset,
            size: usize::try_from(size)?,
            checksum,
        };
        ensure!(
            entries.insert(name, stored).is_none(),
            "duplicate cache key"
        );
        offset += size;
    }
    ensure!(offset == footer.data_size, "incomplete cache directory");
    *remaining -= footer.data_size;
    Ok(entries)
}

pub(super) fn load(path: &Path) -> HashMap<String, StoredFile> {
    let mut entries = HashMap::default();
    if directory(path).is_err() {
        return entries;
    }
    let revision = version();
    let mut remaining = MAX_CACHE_BYTES;
    for (index, path) in paths(path) {
        let result = open(&path).and_then(|file| {
            file.map(|(file, size)| read_shard(file, size, index, revision, &mut remaining))
                .transpose()
        });
        match result {
            Ok(Some(shard)) => {
                entries.extend(shard);
                // Never mix layouts after an interrupted migration. There
                // is at most one pinned descriptor per nonempty shard.
                if index.is_none() {
                    break;
                }
            }
            Ok(None) => {}
            Err(error) => log::warn!("Rebuilding unreadable local symbol cache: {error}"),
        }
    }
    entries
}

// A source can still match the fingerprint after its cached record failed
// validation. Force just its shard through serialization in that case.
#[derive(Default)]
pub(super) struct Repairs([bool; SHARD_COUNT]);

impl Repairs {
    pub(super) fn mark(&mut self, name: &str) {
        self.0[shard(name)] = true;
    }
}

pub(super) struct WriteLease {
    path: PathBuf,
    active: Mutex<bool>,
}

impl WriteLease {
    pub(super) fn new(path: PathBuf) -> Arc<Self> {
        static WRITERS: LazyLock<Mutex<HashMap<PathBuf, Weak<WriteLease>>>> =
            LazyLock::new(Mutex::default);
        let lease = Arc::new(Self {
            path,
            active: Mutex::new(true),
        });
        let mut writers = WRITERS.lock();
        writers.retain(|_, writer| writer.strong_count() > 0);
        if let Some(previous) = writers.insert(lease.path.clone(), Arc::downgrade(&lease))
            && let Some(previous) = previous.upgrade()
        {
            previous.cancel();
        }
        lease
    }

    pub(super) fn cancel(&self) {
        *self.active.lock() = false;
    }

    pub(super) fn load(&self) -> HashMap<String, StoredFile> {
        if !*self.active.lock() {
            return HashMap::default();
        }
        load(&self.path)
    }

    pub(super) fn save(&self, files: &[Arc<IndexedFile>], repairs: &Repairs) -> Result<()> {
        let publication = self.prepare(files, repairs, MAX_CACHE_BYTES)?;
        self.publish(publication)
    }

    fn prepare(
        &self,
        files: &[Arc<IndexedFile>],
        repairs: &Repairs,
        mut remaining: u64,
    ) -> Result<Publication> {
        if !*self.active.lock() {
            return Ok(Publication::default());
        }
        let parent = self
            .path
            .parent()
            .context("missing symbol index directory")?;
        fs::create_dir_all(parent)?;
        directory(&self.path)?;
        let revision = version();
        let mut groups: [Vec<&IndexedFile>; SHARD_COUNT + 1] = std::array::from_fn(|_| Vec::new());
        for file in files {
            let group = if files.len() > SHARD_THRESHOLD {
                shard(file.path.path.as_unix_str())
            } else {
                SHARD_COUNT
            };
            groups[group].push(file);
        }
        let mut publication = Publication::default();
        let mut pending = Vec::new();
        for (index, path) in paths(&self.path) {
            let group = &mut groups[index.unwrap_or(SHARD_COUNT)];
            let (mut old, old_size) = match open(&path) {
                Ok(Some((file, size))) => (Some(file), size),
                Ok(None) => (None, 0),
                Err(error) => {
                    publication.failure.get_or_insert(error);
                    continue;
                }
            };
            if group.is_empty() {
                if old.is_some() {
                    publication.changes.push(Change {
                        index,
                        path,
                        old_size,
                        replacement: None,
                    });
                }
                continue;
            }
            // Completion order depends on parser scheduling and query
            // priority. Neither can change a shard's identity or its bytes.
            group.sort_unstable_by_key(|file| file.path.path.as_unix_str());
            let fingerprint = fingerprint(revision, group)?;
            let repair = index.map_or_else(|| repairs.0.contains(&true), |index| repairs.0[index]);
            if !repair
                && old_size <= remaining
                && let Some(file) = &mut old
                && let Ok(footer) = Footer::read(file, old_size)
                && footer.fingerprint == fingerprint
            {
                remaining -= old_size;
            } else {
                pending.push((index, path, old_size, fingerprint));
            }
        }
        // Reserve unchanged shards first. A large edit must not evict
        // unrelated records or multiply the root budget by the shard count.
        for (index, path, old_size, fingerprint) in pending {
            if !*self.active.lock() {
                return Ok(Publication::default());
            }
            let group = &groups[index.unwrap_or(SHARD_COUNT)];
            let replacement = match self.stage(parent, group, revision, &fingerprint, remaining) {
                Ok(replacement) => replacement,
                Err(error) => {
                    publication.failure.get_or_insert(error);
                    continue;
                }
            };
            if let Some((_, size)) = &replacement {
                remaining -= size;
            }
            publication.changes.push(Change {
                index,
                path,
                old_size,
                replacement,
            });
        }
        Ok(publication)
    }

    fn stage(
        &self,
        parent: &Path,
        files: &[&IndexedFile],
        revision: Version,
        fingerprint: &str,
        budget: u64,
    ) -> Result<Option<(TempPath, u64)>> {
        let mut temp = NamedTempFile::new_in(parent)?;
        let mut writer = BufWriter::new(temp.as_file_mut());
        let mut directory = Vec::with_capacity(files.len());
        let mut bytes = Vec::new();
        let mut size = (FOOTER_SIZE + PROOF_SIZE) as u64;
        for file in files {
            if !*self.active.lock() {
                return Ok(None);
            }
            bytes.clear();
            serde_json::to_writer(&mut bytes, file.data.as_ref())?;
            bytes.push(b'\n');
            size += bytes.len() as u64;
            if size > budget {
                return Ok(None);
            }
            writer.write_all(&bytes)?;
            directory.push((
                file.path.path.as_unix_str(),
                bytes.len() as u64,
                digest(&bytes),
            ));
        }
        bytes.clear();
        serde_json::to_writer(&mut bytes, &(revision, directory))?;
        bytes.push(b'\n');
        size += bytes.len() as u64;
        if size > budget {
            return Ok(None);
        }
        writeln!(writer, "{fingerprint}{}", digest(&bytes))?;
        writer.write_all(&bytes)?;
        writeln!(writer, "{:20}", bytes.len())?;
        writer.flush()?;
        drop(writer);
        ensure!(
            temp.as_file().metadata()?.len() == size,
            "invalid cache output"
        );
        Ok(Some((temp.into_temp_path(), size)))
    }

    fn publish(&self, mut publication: Publication) -> Result<()> {
        // A bad destination cannot block privacy cleanup elsewhere. Never
        // count a failed removal as capacity for a growing shard.
        let mut growing = Vec::new();
        let mut required = 0u64;
        for change in publication.changes {
            if !*self.active.lock() {
                return Ok(());
            }
            if let Some((_, size)) = &change.replacement
                && *size > change.old_size
            {
                required += *size - change.old_size;
                growing.push(change);
            } else if let Err(error) = self.publish_one(change) {
                publication.failure.get_or_insert(error);
            }
        }
        if !growing.is_empty() && publication.failure.is_none() && *self.active.lock() {
            publication.failure = self.check_growth(required).err();
        }
        for change in growing {
            if !*self.active.lock() {
                return Ok(());
            }
            let result = if publication.failure.is_some() {
                self.clear_withdrawn(change)
            } else {
                self.publish_one(change)
            };
            if let Err(error) = result {
                publication.failure.get_or_insert(error);
            }
        }
        publication.failure.map_or(Ok(()), Err)
    }

    fn check_growth(&self, mut required: u64) -> Result<()> {
        // Even a shard that needed no edits may have been replaced while
        // the others were being encoded. Only growth needs a fresh budget.
        directory(&self.path)?;
        for (_, path) in paths(&self.path) {
            if let Some((_, size)) = open(&path)? {
                required = required.saturating_add(size);
            }
        }
        ensure!(
            required <= MAX_CACHE_BYTES,
            "symbol cache exceeds root budget"
        );
        Ok(())
    }

    fn clear_withdrawn(&self, mut change: Change) -> Result<()> {
        if change.old_size == 0 {
            return Ok(());
        }
        let Some((staged, staged_size)) = &change.replacement else {
            return Ok(());
        };
        // An addition can outweigh a removed private entry. Only on the
        // failure path compare validated directories, without decoding any
        // records. Pure additions can leave the original shard intact.
        let revision = version();
        let members = |path: &Path, expected: u64| {
            let (file, size) = open(path)?.context("missing symbol cache shard")?;
            ensure!(size == expected, "symbol cache changed during cleanup");
            let mut remaining = MAX_CACHE_BYTES;
            read_shard(file, size, change.index, revision, &mut remaining)
        };
        let withdrawn = {
            let previous = members(&change.path, change.old_size)?;
            let next = members(staged.as_ref(), *staged_size)?;
            previous.keys().any(|name| !next.contains_key(name))
        };
        if withdrawn {
            change.replacement = None;
            self.publish_one(change)?;
        }
        Ok(())
    }

    fn publish_one(&self, change: Change) -> Result<()> {
        directory(&change.path)?;
        let current = open(&change.path)?.map(|(_, size)| size);
        ensure!(
            current.unwrap_or_default() == change.old_size,
            "symbol cache changed before publication"
        );
        if let Some((staged, size)) = &change.replacement {
            let (_, length) = open(staged.as_ref())?.context("missing staged symbol cache")?;
            ensure!(length == *size, "staged symbol cache changed");
        }
        // Encoding, flushing and inspection never hold the lease lock.
        let active = self.active.lock();
        if !*active {
            return Ok(());
        }
        if let Some((replacement, _)) = change.replacement {
            replacement.persist(change.path)?;
        } else if current.is_some() {
            fs::remove_file(change.path)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Publication {
    changes: Vec<Change>,
    failure: Option<anyhow::Error>,
}

struct Change {
    index: Option<usize>,
    path: PathBuf,
    old_size: u64,
    replacement: Option<(TempPath, u64)>,
}

fn fingerprint(revision: Version, files: &[&IndexedFile]) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&revision)?);
    for file in files {
        hash.update(file.path.path.as_unix_str().as_bytes());
        hash.update([0]);
        hash.update(file.data.language.as_bytes());
        hash.update([0]);
        hash.update(file.data.digest.as_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProjectEntryId, ProjectPath, WorktreeId, symbol_index::Revision};

    fn fixture(count: usize, text: &str) -> Vec<Arc<IndexedFile>> {
        let data = Arc::new(FileSymbols {
            digest: digest(text.as_bytes()),
            language: "Rust".into(),
            containers: Box::default(),
            records: Box::default(),
        });
        (0..count)
            .map(|number| {
                Arc::new(IndexedFile {
                    path: ProjectPath {
                        worktree_id: WorktreeId::from_usize(1),
                        path: util::rel_path::rel_path(&format!("file{number}.rs")).into(),
                    },
                    revision: Revision {
                        id: ProjectEntryId::from_usize(number),
                        inode: number as u64,
                        mtime: None,
                        size: text.len() as u64,
                        language: None,
                        cacheable: true,
                    },
                    ignored: false,
                    data: data.clone(),
                    parsed_language: None,
                })
            })
            .collect()
    }

    #[test]
    fn prepared_shards_and_cleanup_cannot_outlive_their_write_lease() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let old = WriteLease::new(path.clone());
        let repairs = Repairs::default();
        let original = fixture(1, "original");
        old.save(&original, &repairs)?;
        let older = old.prepare(&fixture(512, "older"), &repairs, MAX_CACHE_BYTES)?;
        assert_eq!(older.changes.len(), SHARD_COUNT + 1);
        assert!(
            older
                .changes
                .iter()
                .any(|change| change.replacement.is_none())
        );
        let current = WriteLease::new(path.clone());
        current.save(&fixture(1, "current"), &repairs)?;
        let saved = fs::read(&path)?;
        drop(current);
        old.publish(older)?;
        assert_eq!(fs::read(&path)?, saved);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);

        let cancelled = WriteLease::new(path.clone());
        let pending = cancelled.prepare(&fixture(512, "cancelled"), &repairs, MAX_CACHE_BYTES)?;
        cancelled.cancel();
        cancelled.publish(pending)?;
        assert_eq!(fs::read(path)?, saved);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn root_budget_includes_directory_and_unchanged_shards() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let writer = WriteLease::new(path.clone());
        let repairs = Repairs::default();
        let files = fixture(512, "source");
        writer.save(&files, &repairs)?;
        let total = || -> io::Result<u64> {
            fs::read_dir(directory.path())?
                .try_fold(0, |sum, entry| Ok(sum + entry?.metadata()?.len()))
        };
        let size = total()?;
        assert_eq!(writer.load().len(), files.len());
        let unchanged = writer.prepare(&files, &repairs, size)?;
        assert!(unchanged.failure.is_none() && unchanged.changes.is_empty());
        let publication = writer.prepare(&files, &repairs, size - 1)?;
        assert_eq!(publication.changes.len(), 1);
        assert!(
            publication
                .changes
                .first()
                .is_some_and(|change| change.replacement.is_none())
        );
        writer.publish(publication)?;
        assert!(total()? < size);
        let partial = writer.load().len();
        assert!(partial > 0 && partial < files.len());
        writer.save(&files, &repairs)?;
        assert_eq!(total()?, size);
        assert_eq!(writer.load().len(), files.len());
        writer.save(&fixture(SHARD_THRESHOLD, "small"), &repairs)?;
        assert!(path.is_file());
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        let small_size = total()?;
        let small = fixture(SHARD_THRESHOLD, "small");
        writer.publish(writer.prepare(&small, &repairs, small_size - 1)?)?;
        assert_eq!(total()?, 0);
        writer.save(&small, &repairs)?;
        assert_eq!(total()?, small_size);
        writer.save(&fixture(SHARD_THRESHOLD + 1, "large"), &repairs)?;
        assert!(!path.exists());
        assert_eq!(writer.load().len(), SHARD_THRESHOLD + 1);
        writer.save(&[], &repairs)?;
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_damaged_size_cannot_use_up_the_read_budget_for_healthy_shards() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let writer = WriteLease::new(path.clone());
        let files = fixture(512, "source");
        writer.save(&files, &Repairs::default())?;
        let intact = files
            .iter()
            .filter(|file| shard(file.path.path.as_unix_str()) != 0)
            .count();
        let first = path.with_extension("00.jsonl");
        fs::File::options()
            .write(true)
            .open(first)?
            .set_len(MAX_CACHE_BYTES)?;
        assert_eq!(writer.load().len(), intact);
        Ok(())
    }

    #[test]
    fn migration_and_failed_removal_retry_leave_no_empty_shard() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let writer = WriteLease::new(path.clone());
        let mut files = fixture(512, "source");
        let repairs = Repairs::default();
        let mut legacy = serde_json::to_vec(&files.first().context("source")?.data)?;
        legacy.push(b'\n');
        let mut old_directory =
            serde_json::to_vec(&((6, version().1), [("file0.rs", legacy.len())]))?;
        old_directory.push(b'\n');
        legacy.extend_from_slice(&old_directory);
        writeln!(legacy, "{:20}", old_directory.len())?;
        fs::write(&path, legacy)?;
        assert!(writer.load().is_empty());
        writer.save(&files, &repairs)?;
        assert!(!path.exists());
        assert_eq!(writer.load().len(), files.len());

        files.retain(|file| shard(file.path.path.as_unix_str()) != 0);
        let publication = writer.prepare(&files, &repairs, MAX_CACHE_BYTES)?;
        assert_eq!(publication.changes.len(), 1);
        let first = path.with_extension("00.jsonl");
        let backup = directory.path().join("saved");
        fs::rename(&first, &backup)?;
        fs::create_dir(&first)?;
        assert!(writer.publish(publication).is_err());
        assert!(first.is_dir());
        fs::remove_dir(&first)?;
        fs::rename(&backup, &first)?;
        writer.save(&files, &repairs)?;
        assert!(!first.exists());
        assert_eq!(writer.load().len(), files.len());
        assert_eq!(fs::read_dir(directory.path())?.count(), SHARD_COUNT - 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linked_cache_entries_are_never_read_replaced_or_removed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let other = directory.path().join("other.jsonl");
        let repairs = Repairs::default();
        WriteLease::new(other.clone()).save(&fixture(2, "other"), &repairs)?;
        let bytes = fs::read(&other)?;
        let writer = WriteLease::new(path.clone());
        for hard_link in [false, true] {
            if hard_link {
                fs::hard_link(&other, &path)?;
            } else {
                std::os::unix::fs::symlink(&other, &path)?;
            }
            assert!(writer.load().is_empty());
            assert!(writer.save(&fixture(2, "replace"), &repairs).is_err());
            assert!(writer.save(&[], &repairs).is_err());
            assert_eq!(fs::read(&other)?, bytes);
            assert_eq!(fs::read(&path)?, bytes);
            fs::remove_file(&path)?;
        }
        writer.save(&fixture(2, "retry"), &repairs)?;
        assert_eq!(writer.load().len(), 2);
        let accepted = fs::read(&path)?;
        assert_ne!(accepted, bytes);
        let pending = writer.prepare(&fixture(2, "next"), &repairs, MAX_CACHE_BYTES)?;
        let (staged, _) = pending
            .changes
            .first()
            .and_then(|change| change.replacement.as_ref())
            .context("pending replacement")?;
        fs::remove_file(staged)?;
        std::os::unix::fs::symlink(&other, staged)?;
        assert!(writer.publish(pending).is_err());
        assert_eq!(fs::read(path)?, accepted);
        assert_eq!(fs::read(other)?, bytes);
        Ok(())
    }

    #[test]
    fn privacy_cleanup_survives_an_unavailable_shard_during_preparation() -> Result<()> {
        check_privacy_cleanup(Blockage::BeforePreparation, 0)
    }

    #[test]
    fn privacy_cleanup_survives_a_shard_replaced_before_publication() -> Result<()> {
        check_privacy_cleanup(Blockage::BeforePublication, 0)
    }

    #[test]
    fn replacing_an_unchanged_shard_blocks_growth_but_not_privacy_cleanup() -> Result<()> {
        check_privacy_cleanup(Blockage::UnchangedShard, 0)
    }

    #[test]
    fn a_growing_shard_with_a_private_member_drops_only_the_stale_copy() -> Result<()> {
        for blockage in [
            Blockage::BeforePreparation,
            Blockage::BeforePublication,
            Blockage::UnchangedShard,
        ] {
            check_privacy_cleanup(blockage, 4)?;
        }
        Ok(())
    }

    enum Blockage {
        BeforePreparation,
        BeforePublication,
        UnchangedShard,
    }

    fn check_privacy_cleanup(blockage: Blockage, additions: usize) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.jsonl");
        let writer = WriteLease::new(path.clone());
        let repairs = Repairs::default();
        let mut files = fixture(512, "source");
        let private = files
            .iter_mut()
            .find(|file| shard(file.path.path.as_unix_str()) == 1)
            .and_then(Arc::get_mut)
            .context("file being marked private")?;
        private.data = Arc::new(FileSymbols {
            digest: digest(b"struct Withdrawn;"),
            language: "Rust".into(),
            containers: Box::new(["".into()]),
            records: Box::new([crate::symbol_index::Record {
                name: "Withdrawn".into(),
                container: 0,
                kind: language::SymbolKind::Struct.to_proto(),
                range: 7..16,
                row: 0,
                item_rows: Default::default(),
                column: 7,
                signature: 0,
            }]),
        });
        let private = private.path.path.as_unix_str().to_owned();
        writer.save(&files, &repairs)?;

        let blocked = path.with_extension("00.jsonl");
        let affected = path.with_extension("01.jsonl");
        let unchanged = path.with_extension("02.jsonl");
        let growing = path.with_extension("03.jsonl");
        let removed = path.with_extension("04.jsonl");
        let previous = fs::read(&unchanged)?;
        let deferred = fs::read(&growing)?;
        let original_size = affected.metadata()?.len();
        assert!(fs::read_to_string(&affected)?.contains("Withdrawn"));
        assert!(writer.load().contains_key(&private));
        let keep_blocked = matches!(blockage, Blockage::UnchangedShard);
        files.retain(|file| {
            let name = file.path.path.as_unix_str();
            let index = shard(name);
            name != private && index != 4 && (keep_blocked || index != 0)
        });
        files.push(
            fixture(1024, "source")
                .into_iter()
                .skip(512)
                .find(|file| shard(file.path.path.as_unix_str()) == 3)
                .context("extra file")?,
        );
        if additions > 0 {
            let new = fixture(2048, "additional source")
                .into_iter()
                .skip(1000)
                .filter(|file| shard(file.path.path.as_unix_str()) == 1)
                .take(additions)
                .collect::<Vec<_>>();
            assert_eq!(new.len(), additions);
            files.extend(new);
        }

        let prepared = (!matches!(blockage, Blockage::BeforePreparation))
            .then(|| writer.prepare(&files, &repairs, MAX_CACHE_BYTES))
            .transpose()?;
        let backup = directory.path().join("saved");
        fs::rename(&blocked, &backup)?;
        fs::create_dir(&blocked)?;
        let marker = blocked.join("untouched");
        fs::write(&marker, b"kept")?;
        let result = match prepared {
            Some(changes) => writer.publish(changes),
            None => writer.save(&files, &repairs),
        };
        assert!(result.is_err());
        assert_eq!(fs::read(&marker)?, b"kept");
        assert!(!writer.load().contains_key(&private));
        if additions == 0 {
            assert!(affected.metadata()?.len() < original_size);
            assert!(!fs::read_to_string(&affected)?.contains("Withdrawn"));
        } else {
            assert!(!affected.exists());
        }
        assert!(!removed.exists());
        assert_eq!(fs::read(&unchanged)?, previous);
        assert_eq!(fs::read(&growing)?, deferred);

        fs::remove_file(marker)?;
        fs::remove_dir(&blocked)?;
        fs::rename(backup, &blocked)?;
        writer.save(&files, &repairs)?;
        assert_eq!(blocked.is_file(), keep_blocked);
        assert_eq!(affected.metadata()?.len() > original_size, additions > 0);
        assert!(!fs::read_to_string(&affected)?.contains("Withdrawn"));
        assert_ne!(fs::read(&growing)?, deferred);
        assert_eq!(writer.load().len(), files.len());
        Ok(())
    }
}
