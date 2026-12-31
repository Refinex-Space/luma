use super::{HistoryChange, HistoryEntry, HistorySource};
use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read as _, Seek as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use util::paths::SanitizedPath;

pub(super) const FILE_LIMIT: usize = 1024 * 1024;
pub(super) const GROUP_LIMIT: usize = 4 * FILE_LIMIT;
pub(super) const FILE_COUNT: usize = 128;
const HEADER_LIMIT: usize = 256 * 1024;
const TOTAL_LIMIT: u64 = 32 * 1024 * 1024;
const RECORD_LIMIT: usize = 60;
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const FORMAT: u32 = 1;
const INVALID: &str = "Invalid or incompatible local history record";
const UNSAFE: &str = "Local history does not allow this file";
const CHANGED: &str = "Local history input changed";

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(super) fn text_allowed(text: &str) -> bool {
    static SECRET: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
        Regex::new(
            r#"(?ix)
        -----BEGIN\s+(?:[A-Z]+\s+)*(?:PRIVATE\s+KEY|CERTIFICATE)-----
        | (?-u:\b)(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|glpat-|AKIA|ASIA|AIza)[a-z0-9_-]{12,}
        | eyJ[a-z0-9_-]{8,}\.[a-z0-9_-]{8,}\.[a-z0-9_-]+
        | [a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s"@]+@
        | bearer\s+[a-z0-9+/._=-]{8,}
        | (?:jdbc:|(?:postgres(?:ql)?|mysql|redis|mongodb|amqp)://)\S+
        | <(?:password|secret|token|credentials?|authorization|api[_-]?key)>\s*[^<\s]
        | (?:api[_\x20-]?key|authorization|cookie|token|password|passwd|secret|private[_-]?key|connection[_-]?string|密码|密钥|令牌)
          ["']?\s*[:=]\s*\S
    "#,
        )
    });
    text.len() <= FILE_LIMIT
        && !text.starts_with('\u{feff}')
        && !text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r'))
        && SECRET.as_ref().is_ok_and(|pattern| !pattern.is_match(text))
}

fn safe_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && name.len() <= 4096
        && !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
        && !lower.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with([' ', '.'])
                || matches!(
                    part,
                    "target"
                        | "build"
                        | "out"
                        | "dist"
                        | "node_modules"
                        | "generated"
                        | "generated-sources"
                        | "generated-test-sources"
                        | "generated-resources"
                        | "generated-test-resources"
                        | "id_rsa"
                        | "id_ecdsa"
                        | "id_ed25519"
                        | "id_dsa"
                )
                || [
                    "secret",
                    "credential",
                    "passwd",
                    "password",
                    "private_key",
                    "api_key",
                    "api-key",
                    "token.",
                ]
                .iter()
                .any(|name| part.contains(name))
                || [
                    ".pem",
                    ".p12",
                    ".pfx",
                    ".key",
                    ".keystore",
                    ".jks",
                    ".cer",
                    ".crt",
                    ".der",
                    ".env",
                ]
                .iter()
                .any(|suffix| part.ends_with(suffix))
        })
}

pub(super) fn relative(root: &Path, path: &Path) -> Result<String> {
    let relative = path.strip_prefix(root).ok().context(UNSAFE)?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!(UNSAFE)
        };
        parts.push(name.to_str().context(UNSAFE)?);
    }
    let name = parts.join("/");
    ensure!(safe_name(&name), UNSAFE);
    Ok(name)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    volume: u64,
    inode: u64,
    created: Option<SystemTime>,
}

fn identity(handle: &File, private: bool) -> Result<Identity> {
    let metadata = handle.metadata()?;
    ensure!(metadata.is_file() || metadata.is_dir(), UNSAFE);
    #[cfg(unix)]
    let (volume, inode) = {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(
            !metadata.is_file() || (metadata.nlink() == 1 && metadata.mode() & 0o7000 == 0),
            UNSAFE
        );
        if private {
            ensure!(
                metadata.uid() == rustix::process::geteuid().as_raw()
                    && metadata.mode() & 0o077 == 0,
                UNSAFE
            );
        }
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let (volume, inode) = {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and the output buffer is writable.
        ensure!(
            unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } != 0
                && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && (!metadata.is_file() || info.nNumberOfLinks == 1),
            UNSAFE
        );
        if private {
            ensure!(
                !metadata.permissions().readonly() && super::windows::private(handle)?,
                UNSAFE
            );
        }
        (
            u64::from(info.dwVolumeSerialNumber),
            u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        )
    };
    #[cfg(not(any(unix, windows)))]
    let (volume, inode) = anyhow::bail!("Local history requires persistent filesystem identities");
    Ok(Identity {
        volume,
        inode,
        created: metadata.created().ok(),
    })
}

fn open(path: &Path, directory: bool) -> Result<File> {
    let meta = path.symlink_metadata()?;
    ensure!(
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        },
        UNSAFE
    );
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options
            .share_mode(3)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_dir() == directory, UNSAFE);
    Ok(file)
}

fn private_dir(path: &Path) -> Result<File> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let created = fs::create_dir(path);
    match created {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error.into()),
        _ => {}
    }
    let directory = open(path, true)?;
    identity(&directory, true)?;
    Ok(directory)
}

#[derive(Clone)]
pub(super) struct Scope {
    pub root: Arc<Path>,
    pub filesystem: Arc<dyn ::fs::Fs>,
    pub inode: u64,
    pub data: PathBuf,
    pub excluded: Vec<Arc<Path>>,
    pub generation: Arc<AtomicU64>,
    pub epoch: u64,
}

impl Scope {
    pub fn current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.epoch
    }

    fn root_identity(&self) -> Result<String> {
        ensure!(self.current(), CHANGED);
        let canonical = self.root.canonicalize()?;
        let canonical = SanitizedPath::new(&canonical).as_path();
        ensure!(canonical == self.root.as_ref(), CHANGED);
        let directory = open(&self.root, true)?;
        let id = identity(&directory, false)?;
        #[cfg(unix)]
        ensure!(id.inode == self.inode, CHANGED);
        let mut hash = Sha256::new();
        hash.update(canonical.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(serde_json::to_vec(&id)?);
        // Git linked worktrees have separate .git indirection files. No
        // repository metadata or branch name is read into the history.
        let git = self.root.join(".git");
        match git.symlink_metadata() {
            Ok(meta) => hash.update(serde_json::to_vec(&identity(
                &open(&git, meta.is_dir())?,
                false,
            )?)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    fn check_vacancy(&self, directory: &Path, missing: &Path) -> Result<()> {
        let parent = open(directory, true)?;
        let id = identity(&parent, false)?;
        ensure!(
            SanitizedPath::new(&directory.canonicalize()?).as_path() == directory
                && !parent.metadata()?.permissions().readonly(),
            UNSAFE
        );
        #[cfg(unix)]
        {
            use rustix::fs::{Access, access};
            access(directory, Access::WRITE_OK | Access::EXEC_OK)?;
        }
        ensure!(
            missing
                .symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                && identity(&open(directory, true)?, false)? == id
                && self.current(),
            CHANGED
        );
        Ok(())
    }

    pub(super) fn source(&self, name: &str) -> Result<Option<(String, Fingerprint)>> {
        self.read_source(name, None)
    }

    // The caller can reuse a content policy check only for the exact bytes
    // already accepted in this transaction. File identity is never cached.
    fn read_source(
        &self,
        name: &str,
        checked_digest: Option<&str>,
    ) -> Result<Option<(String, Fingerprint)>> {
        ensure!(self.current() && safe_name(name), UNSAFE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(self.root.symlink_metadata()?.ino() == self.inode, CHANGED);
        }
        let path = self.root.join(name);
        let mut directory = self.root.to_path_buf();
        for component in Path::new(name).parent().context(UNSAFE)?.components() {
            let child = directory.join(component);
            match child.symlink_metadata() {
                Ok(metadata) => ensure!(metadata.is_dir(), UNSAFE),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.check_vacancy(&directory, &child)?;
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            }
            directory = child;
        }
        ensure!(
            SanitizedPath::new(&directory.canonicalize()?).as_path() == directory,
            UNSAFE
        );
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.check_vacancy(&directory, &path)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
            Ok(meta) => ensure!(meta.is_file() && meta.len() <= FILE_LIMIT as u64, UNSAFE),
        }
        let handle = open(&path, false)?;
        let id = identity(&handle, false)?;
        let metadata = handle.metadata()?;
        ensure!(
            metadata.len() <= FILE_LIMIT as u64
                && !metadata.permissions().readonly()
                && SanitizedPath::new(&::fs::FileHandle::current_path(&handle, &self.filesystem)?)
                    .as_path()
                    == path,
            UNSAFE
        );
        let mut text = String::new();
        (&handle)
            .take(FILE_LIMIT as u64 + 1)
            .read_to_string(&mut text)?;
        let modified = metadata.modified()?;
        let current = handle.metadata()?;
        ensure!(
            self.current()
                && text.len() as u64 == metadata.len()
                && current.modified()? == modified
                && current.permissions() == metadata.permissions()
                && current.len() == metadata.len()
                && identity(&open(&path, false)?, false)? == id,
            CHANGED
        );
        let digest = digest(text.as_bytes());
        if let Some(checked) = checked_digest {
            ensure!(digest == checked, CHANGED);
        } else {
            ensure!(text_allowed(&text), CHANGED);
        }
        let fingerprint = Fingerprint {
            id,
            modified,
            digest,
            #[cfg(unix)]
            mode: std::os::unix::fs::MetadataExt::mode(&metadata),
        };
        Ok(Some((text, fingerprint)))
    }

    fn store(&self) -> Result<Store> {
        let key = self.root_identity()?;
        ensure!(
            self.data.is_absolute()
                && !self
                    .excluded
                    .iter()
                    .any(|worktree| self.data.starts_with(worktree)),
            UNSAFE
        );
        let parent = self
            .data
            .ancestors()
            .find(|path| path.exists())
            .context(UNSAFE)?;
        ensure!(
            SanitizedPath::new(&parent.canonicalize()?).as_path() == parent,
            UNSAFE
        );
        fs::create_dir_all(&self.data)?;
        ensure!(
            SanitizedPath::new(&self.data.canonicalize()?).as_path() == self.data,
            UNSAFE
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = self.data.symlink_metadata()?;
            ensure!(
                meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o022 == 0,
                UNSAFE
            );
        }
        let base = self.data.join("local-history");
        ensure!(
            !self.excluded.iter().any(|tree| tree.starts_with(&base)),
            UNSAFE
        );
        let parent = private_dir(&base)?;
        let directory = base.join(&key);
        let handle = private_dir(&directory)?;
        let lock = directory.join(".lock");
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let lock = options.open(lock)?;
        ensure!(lock.metadata()?.is_file(), UNSAFE);
        identity(&lock, true)?;
        lock.lock()?;
        ensure!(self.current() && self.root_identity()? == key, CHANGED);
        Ok(Store {
            key,
            directory,
            _parent: parent,
            handle,
            _lock: lock,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fingerprint {
    id: Identity,
    modified: SystemTime,
    digest: String,
    #[cfg(unix)]
    mode: u32,
}

impl Fingerprint {
    pub(super) fn mode(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            Some(self.mode & 0o777)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub(super) fn inode(&self) -> u64 {
        self.id.inode
    }

    pub(super) fn matches_metadata(&self, inode: u64, mtime: ::fs::MTime) -> bool {
        self.inode() == inode
            && self.modified.duration_since(UNIX_EPOCH).is_ok_and(|time| {
                mtime.to_seconds_and_nanos_for_persistence()
                    == Some((time.as_secs(), time.subsec_nanos()))
            })
    }

    fn same_file(&self, other: &Self) -> bool {
        self.id == other.id && self.mode() == other.mode()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Item {
    pub old: Option<String>,
    pub new: Option<String>,
    before_len: usize,
    before_digest: String,
    after_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_disk: Option<Fingerprint>,
    disk: Option<Fingerprint>,
    #[serde(skip)]
    chain: Vec<Link>,
    #[serde(skip)]
    disconnected: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Link {
    id: Arc<str>,
    path: Arc<str>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    key: String,
    timestamp: u64,
    source: HistorySource,
    nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces: Option<String>,
    files: Vec<Item>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub entry: HistoryEntry,
    pub files: Vec<Item>,
    nonce: String,
    replaces: Option<String>,
    size: u64,
}

impl Record {
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .flat_map(Item::revision_paths)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }

    fn refreshes(&self, prior: &Record) -> bool {
        if self.replaces.as_ref() != Some(&prior.entry.id)
            || self.nonce != prior.nonce
            || self.entry.timestamp != prior.entry.timestamp
            || self.entry.source != prior.entry.source
            || self.files.len() != prior.files.len()
        {
            return false;
        }
        let mut changed = false;
        for (current, previous) in self.files.iter().zip(&prior.files) {
            if current == previous {
                continue;
            }
            let mut expected = previous.clone();
            let (Some(before), Some(after)) = (&mut expected.disk, &current.disk) else {
                return false;
            };
            before.modified = after.modified;
            if changed || *current != expected {
                return false;
            }
            changed = true;
        }
        changed
    }

    fn refresh_target<'a>(
        records: &'a [Record],
        name: &str,
        before: &Fingerprint,
    ) -> Option<&'a Record> {
        // Never skip past an intervening rewrite, even if an older revision
        // happened to have exactly the same text.
        let latest = records.iter().find(|record| {
            record.entry.saved
                && record
                    .files
                    .iter()
                    .any(|file| file.paths().any(|path| path == name))
        })?;
        (latest.entry.source.is_file_operation()
            && latest
                .files
                .iter()
                .any(|file| file.new.as_deref() == Some(name) && file.after_disk() == Some(before)))
        .then_some(latest)
    }

    fn project(records: &mut [Self]) {
        // Each edge must use the next operation on the same path. Searching
        // past a mismatch could splice a different occupant into the chain.
        let mut next: BTreeMap<String, (&HistoryEntry, &Item)> = BTreeMap::new();
        for record in records.iter_mut().filter(|record| record.entry.saved) {
            for item in &mut record.files {
                let end = item.new.clone();
                if record.entry.source.is_file_operation()
                    && let Some(path) = end.as_ref().or(item.old.as_ref())
                    && let Some((entry, successor)) = next.get(path)
                {
                    if entry.source.is_file_operation()
                        && entry.timestamp > record.entry.timestamp
                        && end.is_some()
                        && end == successor.old
                        && item.disk == successor.before_disk
                    {
                        item.chain.push(Link {
                            id: Arc::from(entry.id.as_str()),
                            path: Arc::from(path.as_str()),
                        });
                        item.chain.extend_from_slice(&successor.chain);
                        item.disconnected = successor.disconnected;
                        if item.old.is_none() && successor.new.is_none() {
                            // Undoing creation after deletion has no remaining target.
                            item.new = item.chain.last().map(|link| link.path.to_string());
                            item.disk = None;
                            item.disconnected = true;
                        } else {
                            item.new.clone_from(&successor.new);
                            item.disk.clone_from(&successor.disk);
                            item.after_digest.clone_from(&successor.after_digest);
                        }
                    } else {
                        item.disconnected = true;
                    }
                }
                for path in item.old.iter().chain(&end) {
                    next.insert(path.clone(), (&record.entry, item));
                }
            }
        }
    }
}

struct Store {
    key: String,
    directory: PathBuf,
    _parent: File,
    handle: File,
    _lock: File,
}

impl Store {
    fn verify(&self) -> Result<()> {
        ensure!(
            identity(&self.handle, true)? == identity(&open(&self.directory, true)?, true)?,
            UNSAFE
        );
        Ok(())
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), INVALID);
        Ok(self.directory.join(format!("{id}.lh")))
    }

    fn remove(&self, id: &str) -> Result<()> {
        self.verify()?;
        let path = self.path(id)?;
        match path.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_file(), UNSAFE),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        identity(&open(&path, false)?, true)?;
        fs::remove_file(path)?;
        Ok(())
    }

    fn ids(&self) -> Result<Vec<String>> {
        self.verify()?;
        let mut ids = Vec::new();
        for item in self.directory.read_dir()? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(id) = name.strip_suffix(".lh").filter(|id| valid_id(id)) {
                ensure!(ids.len() < RECORD_LIMIT * 4, INVALID);
                ids.push(id.to_owned());
            } else if name.starts_with(".pending-") && item.file_type()?.is_file() {
                // All writers hold the partition lock from tempfile creation
                // through atomic publication, so these belong to interrupted writes.
                identity(&open(&item.path(), false)?, true)?;
                fs::remove_file(item.path())?;
            }
        }
        Ok(ids)
    }

    fn header(&self, id: &str) -> Result<(Record, File)> {
        self.verify()?;
        let mut file = open(&self.path(id)?, false)?;
        identity(&file, true)?;
        let size = file.metadata()?.len();
        ensure!(size <= (HEADER_LIMIT + GROUP_LIMIT + 4) as u64, INVALID);
        let mut length = [0; 4];
        file.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        ensure!(length <= HEADER_LIMIT, INVALID);
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes)?;
        ensure!(digest(&bytes) == id, INVALID);
        let manifest: Manifest = serde_json::from_slice(&bytes).ok().context(INVALID)?;
        ensure!(
            manifest.version == FORMAT
                && manifest.key == self.key
                && manifest.replaces.as_ref().is_none_or(|prior| {
                    manifest.source.is_file_operation() && prior != id && valid_id(prior)
                })
                && !manifest.files.is_empty()
                && manifest.files.len() <= FILE_COUNT,
            INVALID
        );
        let mut total = 0;
        let mut names = BTreeSet::new();
        for item in &manifest.files {
            ensure!(item.valid(manifest.source), INVALID);
            for name in item.paths() {
                ensure!(safe_name(name) && names.insert(name), INVALID);
            }
            total += item.before_len;
        }
        ensure!(
            total <= GROUP_LIMIT && (total + length + 4) as u64 == size,
            INVALID
        );
        let entry = HistoryEntry {
            id: id.to_owned(),
            source: manifest.source,
            timestamp: manifest.timestamp,
            primary_path: manifest
                .files
                .first()
                .and_then(|item| item.new.as_ref().or(item.old.as_ref()))
                .context(INVALID)?
                .clone(),
            file_count: manifest.files.len(),
            saved: manifest.source.is_saved(),
        };
        Ok((
            Record {
                entry,
                files: manifest.files,
                nonce: manifest.nonce,
                replaces: manifest.replaces,
                size,
            },
            file,
        ))
    }

    fn prune(&self, time: u64) -> Result<Vec<Record>> {
        self.prune_to(time, TOTAL_LIMIT)
    }

    fn history(&self) -> Result<Vec<Record>> {
        let mut records = self.prune(now()?)?;
        Record::project(&mut records);
        Ok(records)
    }

    fn verify_chain(&self, record: &Record, scope: &Scope) -> Result<()> {
        // A directory move can contribute many links from one manifest.
        // Read it once and skip unrelated bodies outside the reviewed paths.
        let mut links: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for link in record.files.iter().flat_map(|item| &item.chain) {
            links.entry(&link.id).or_default().insert(&link.path);
        }
        for (id, mut paths) in links {
            ensure!(scope.current(), CHANGED);
            let (linked, mut file) = self.header(id)?;
            for item in linked.files {
                if item.old.as_deref().is_some_and(|name| paths.remove(name)) {
                    ensure!(scope.current(), CHANGED);
                    item.read_before(&mut file)?;
                } else {
                    file.seek_relative(item.before_len as i64)?;
                }
            }
            ensure!(paths.is_empty(), INVALID);
        }
        Ok(())
    }

    fn prune_to(&self, time: u64, limit: u64) -> Result<Vec<Record>> {
        let mut entries = Vec::new();
        for id in self.ids()? {
            let record = match self.header(&id) {
                Ok((record, _)) => record,
                Err(error)
                    if error.to_string() == INVALID
                        || error
                            .downcast_ref::<io::Error>()
                            .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof) =>
                {
                    // A newer client may own an unfamiliar format. Leave the file
                    // intact for that client or an explicit Clear History request.
                    log::warn!("Skipping an incompatible or damaged local history record");
                    continue;
                }
                Err(error) => return Err(error),
            };
            entries.push(record);
        }
        self.recover_refreshes(&mut entries)?;
        self.retain(entries, time, limit)
    }

    fn recover_refreshes(&self, entries: &mut Vec<Record>) -> Result<()> {
        // A crash between publishing the refreshed header and unlinking the
        // original can leave two IDs. A claimed predecessor alone cannot
        // authorize deleting any history.
        let mut duplicates = BTreeSet::new();
        for replacement in entries.iter() {
            if let Some(id) = &replacement.replaces
                && let Some(original) = entries.iter().find(|record| record.entry.id == *id)
                && replacement.refreshes(original)
                && self.bodies_match(replacement)?
                && self.bodies_match(original)?
            {
                duplicates.insert(id.clone());
            }
        }
        for id in &duplicates {
            self.remove(id)?;
        }
        entries.retain(|record| !duplicates.contains(&record.entry.id));
        Ok(())
    }

    fn bodies_match(&self, record: &Record) -> Result<bool> {
        let (verified, mut file) = self.header(&record.entry.id)?;
        ensure!(verified == *record, CHANGED);
        for item in &record.files {
            let mut hash = Sha256::new();
            let length = item.before_len as u64;
            if io::copy(&mut (&mut file).take(length), &mut hash)? != length
                || format!("{:x}", hash.finalize()) != item.before_digest
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn retain(&self, mut entries: Vec<Record>, time: u64, limit: u64) -> Result<Vec<Record>> {
        entries.sort_unstable_by(|a, b| {
            b.entry
                .timestamp
                .cmp(&a.entry.timestamp)
                .then_with(|| b.entry.id.cmp(&a.entry.id))
        });
        let mut used = 0;
        let mut kept = Vec::new();
        for record in entries {
            if record.entry.timestamp > time.saturating_add(60_000)
                || time.saturating_sub(record.entry.timestamp) > MAX_AGE.as_millis() as u64
            {
                self.remove(&record.entry.id)?;
                continue;
            }
            used += record.size;
            if used > limit || kept.len() >= RECORD_LIMIT {
                self.remove(&record.entry.id)?;
            } else {
                kept.push(record);
            }
        }
        Ok(kept)
    }
}

impl Item {
    pub(super) fn before_disk(&self) -> Option<&Fingerprint> {
        self.before_disk.as_ref()
    }

    pub(super) fn after_disk(&self) -> Option<&Fingerprint> {
        self.disk.as_ref()
    }

    fn valid(&self, source: HistorySource) -> bool {
        if (self.old.is_none() && self.new.is_none())
            || self.before_len > FILE_LIMIT
            || (self.old.is_none() && (self.before_len != 0 || self.before_digest != digest(b"")))
            || (self.new.is_none() && self.after_digest != digest(b""))
            || self.new.is_some() != self.disk.is_some()
            || !valid_id(&self.before_digest)
            || !valid_id(&self.after_digest)
        {
            return false;
        }
        if !source.is_file_operation() {
            return self.before_disk.is_none()
                && (source == HistorySource::Java || self.old == self.new);
        }
        if self.old.is_some() != self.before_disk.is_some()
            || self
                .before_disk()
                .is_some_and(|file| file.digest != self.before_digest)
            || self
                .after_disk()
                .is_some_and(|file| file.digest != self.after_digest)
        {
            return false;
        }
        match source {
            HistorySource::Create => self.old.is_none(),
            HistorySource::Delete => self.new.is_none(),
            HistorySource::Save | HistorySource::Rename => self
                .before_disk()
                .zip(self.after_disk())
                .is_some_and(|(before, after)| {
                    before.same_file(after)
                        && if source == HistorySource::Save {
                            self.old == self.new && self.before_digest != self.after_digest
                        } else {
                            self.old != self.new && self.before_digest == self.after_digest
                        }
                }),
            HistorySource::Restore => true,
            _ => false,
        }
    }

    fn read_before(&self, file: &mut File) -> Result<String> {
        let mut bytes = vec![0; self.before_len];
        file.read_exact(&mut bytes)?;
        ensure!(digest(&bytes) == self.before_digest, INVALID);
        let before = String::from_utf8(bytes).ok().context(INVALID)?;
        ensure!(text_allowed(&before), UNSAFE);
        Ok(before)
    }

    fn accepts(&self, source: HistorySource, text: &str, actual: &Fingerprint) -> bool {
        let Some(expected) = &self.disk else {
            return false;
        };
        if expected == actual {
            return true;
        }
        // RealFs::save truncates the existing file. A saved editor operation
        // acquires a new mtime and digest, but never a new file identity.
        if source.is_saved() || !expected.same_file(actual) {
            return false;
        }
        digest(text.replace("\r\n", "\n").replace('\r', "\n").as_bytes()) == self.after_digest
    }

    fn revision_paths(&self) -> impl Iterator<Item = &str> {
        self.paths()
            .map(String::as_str)
            .chain(self.chain.iter().map(|link| link.path.as_ref()))
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &String> {
        self.old.iter().chain(
            self.new
                .iter()
                .filter(|name| Some(*name) != self.old.as_ref()),
        )
    }
}

pub(super) struct Prepared {
    manifest: Manifest,
    bodies: Vec<String>,
}

impl Scope {
    pub fn prepare(&self, source: HistorySource, changes: Vec<HistoryChange>) -> Result<Prepared> {
        ensure!(
            !source.is_file_operation() && changes.len() <= FILE_COUNT,
            INVALID
        );
        let before = vec![None; changes.len()];
        self.prepare_changes(source, changes, before)
    }

    pub(super) fn prepare_disk(
        &self,
        source: HistorySource,
        changes: Vec<HistoryChange>,
        before: Vec<Option<Fingerprint>>,
    ) -> Result<Prepared> {
        ensure!(source.is_file_operation(), INVALID);
        self.prepare_changes(source, changes, before)
    }

    fn prepare_changes(
        &self,
        source: HistorySource,
        changes: Vec<HistoryChange>,
        before: Vec<Option<Fingerprint>>,
    ) -> Result<Prepared> {
        ensure!(
            !changes.is_empty() && changes.len() <= FILE_COUNT && changes.len() == before.len(),
            INVALID
        );
        let key = self.root_identity()?;
        let mut files = Vec::new();
        let mut bodies = Vec::new();
        let mut total = 0;
        let mut names = BTreeSet::new();
        for (change, before_disk) in changes.into_iter().zip(before) {
            ensure!(
                text_allowed(&change.before) && text_allowed(&change.after),
                UNSAFE
            );
            total += change.before.len().max(change.after.len());
            ensure!(total <= GROUP_LIMIT, "Local history operation is too large");
            let old = change
                .old_path
                .as_deref()
                .map(|path| relative(&self.root, path))
                .transpose()?;
            let new = change
                .new_path
                .as_deref()
                .map(|path| relative(&self.root, path))
                .transpose()?;
            ensure!(old.is_some() || new.is_some(), INVALID);
            ensure!(old.is_some() || change.before.is_empty(), INVALID);
            ensure!(new.is_some() || change.after.is_empty(), INVALID);
            if old != new
                && let Some(path) = &old
            {
                ensure!(self.source(path)?.is_none(), CHANGED);
            }
            let after_digest = digest(change.after.as_bytes());
            let disk = if let Some(path) = &new {
                let (text, disk) = self
                    .read_source(path, source.is_saved().then_some(after_digest.as_str()))?
                    .context(CHANGED)?;
                ensure!(!source.is_saved() || text == change.after, CHANGED);
                Some(disk)
            } else {
                None
            };
            let item = Item {
                old,
                new,
                before_disk,
                disk,
                before_len: change.before.len(),
                before_digest: digest(change.before.as_bytes()),
                after_digest,
                chain: Vec::new(),
                disconnected: false,
            };
            ensure!(item.valid(source), INVALID);
            for name in item.paths() {
                ensure!(names.insert(name.clone()), "Duplicate local history path");
            }
            files.push(item);
            bodies.push(change.before);
        }
        Ok(Prepared {
            manifest: Manifest {
                version: FORMAT,
                key,
                timestamp: now()?,
                source,
                files,
                nonce: format!("{:032x}", rand::random::<u128>()),
                replaces: None,
            },
            bodies,
        })
    }

    pub fn publish(&self, mut prepared: Prepared) -> Result<String> {
        let store = self.store()?;
        ensure!(store.key == prepared.manifest.key, CHANGED);
        let time = now()?;
        ensure!(
            time.saturating_sub(prepared.manifest.timestamp) <= MAX_AGE.as_millis() as u64,
            CHANGED
        );
        // The manifest uses milliseconds. Only the partition lock can order
        // independent writers that prepared changes within the same tick.
        let records = store.prune(time)?;
        if let Some(latest) = records.first() {
            prepared.manifest.timestamp = prepared
                .manifest
                .timestamp
                .max(latest.entry.timestamp.checked_add(1).context(CHANGED)?);
        }
        self.write(&store, records, prepared, None)
    }

    #[cfg(test)]
    fn refresh_saved(&self, name: &str, before: &Fingerprint, after: &Fingerprint) -> Result<()> {
        if let Some(record) = self.record_to_refresh(name, before)? {
            self.refresh_saved_checked(name, before, after, &record)?;
        }
        Ok(())
    }

    pub(super) fn record_to_refresh(
        &self,
        name: &str,
        before: &Fingerprint,
    ) -> Result<Option<Record>> {
        ensure!(self.current() && safe_name(name), UNSAFE);
        if !self
            .data
            .join("local-history")
            .join(self.root_identity()?)
            .try_exists()?
        {
            return Ok(None);
        }
        let records = self.store()?.prune(now()?)?;
        Ok(Record::refresh_target(&records, name, before).cloned())
    }

    pub(super) fn refresh_saved_checked(
        &self,
        name: &str,
        before: &Fingerprint,
        after: &Fingerprint,
        record: &Record,
    ) -> Result<()> {
        ensure!(
            self.current()
                && safe_name(name)
                && before.same_file(after)
                && before.digest == after.digest,
            CHANGED
        );
        let store = self.store()?;
        let records = store.prune(now()?)?;
        ensure!(
            Record::refresh_target(&records, name, before) == Some(record),
            CHANGED
        );
        if before == after {
            return Ok(());
        }
        let mut files = record.files.clone();
        let target = files
            .iter_mut()
            .find(|file| file.new.as_deref() == Some(name))
            .context(CHANGED)?;
        target.disk = Some(after.clone());
        let (_, mut file) = store.header(&record.entry.id)?;
        let bodies = files
            .iter()
            .map(|item| {
                ensure!(self.current(), CHANGED);
                item.read_before(&mut file)
            })
            .collect::<Result<_>>()?;
        drop(file);
        let prepared = Prepared {
            manifest: Manifest {
                version: FORMAT,
                key: store.key.clone(),
                timestamp: record.entry.timestamp,
                source: record.entry.source,
                files,
                nonce: record.nonce.clone(),
                replaces: Some(record.entry.id.clone()),
            },
            bodies,
        };
        self.write(&store, records, prepared, Some((&record.entry.id, name)))?;
        Ok(())
    }

    fn write(
        &self,
        store: &Store,
        mut records: Vec<Record>,
        prepared: Prepared,
        refresh: Option<(&str, &str)>,
    ) -> Result<String> {
        let header = serde_json::to_vec(&prepared.manifest)?;
        ensure!(
            header.len() <= HEADER_LIMIT,
            "Local history manifest is too large"
        );
        let id = digest(&header);
        let destination = store.path(&id)?;
        let mut staged = tempfile::Builder::new()
            .prefix(".pending-")
            .tempfile_in(&store.directory)?;
        identity(staged.as_file(), true)?;
        staged.write_all(&(header.len() as u32).to_le_bytes())?;
        staged.write_all(&header)?;
        for body in prepared.bodies {
            ensure!(self.current(), CHANGED);
            staged.write_all(body.as_bytes())?;
        }
        // On macOS sync_all also drains the drive cache. A new save orders the
        // file with fsync, then flushes the volume once with the directory below.
        // Keep both full barriers for replacements and destructive operations.
        #[cfg(target_os = "macos")]
        if refresh.is_none()
            && matches!(
                prepared.manifest.source,
                HistorySource::Save | HistorySource::Create
            )
        {
            rustix::fs::fsync(staged.as_file())?;
        } else {
            staged.as_file().sync_all()?;
        }
        #[cfg(not(target_os = "macos"))]
        staged.as_file().sync_all()?;
        for file in &prepared.manifest.files {
            if let Some((_, name)) = refresh
                && file.new.as_deref() != Some(name)
            {
                continue;
            }
            if refresh.is_none()
                && file.old != file.new
                && let Some(old) = &file.old
            {
                ensure!(self.source(old)?.is_none(), CHANGED);
            }
            if let Some(new) = &file.new {
                let checked = prepared
                    .manifest
                    .source
                    .is_saved()
                    .then_some(file.after_digest.as_str());
                let (text, current) = self.read_source(new, checked)?.context(CHANGED)?;
                ensure!(
                    file.accepts(prepared.manifest.source, &text, &current),
                    CHANGED
                );
            }
        }
        store.verify()?;
        ensure!(
            self.root_identity()? == store.key && self.current(),
            CHANGED
        );
        staged
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
        let mut replaced = false;
        let commit = (|| {
            ensure!(self.current(), CHANGED);
            // The same partition lock still covers all previously checked
            // headers. Only the newly published record needs a read back.
            let (published, _) = store.header(&id)?;
            if let Some((previous, _)) = refresh {
                let original = records
                    .iter()
                    .find(|record| record.entry.id == previous)
                    .context(CHANGED)?;
                ensure!(published.refreshes(original), CHANGED);
                store.remove(previous)?;
                replaced = true;
                records.retain(|record| record.entry.id != previous);
            }
            records.push(published);
            let entries = store.retain(records, now()?, TOTAL_LIMIT)?;
            ensure!(entries.iter().any(|record| record.entry.id == id), CHANGED);
            #[cfg(unix)]
            store.handle.sync_all()?;
            ensure!(self.current(), CHANGED);
            anyhow::Ok(())
        })();
        if let Err(error) = commit {
            if !replaced || !self.current() {
                store.remove(&id)?;
            }
            return Err(error);
        }
        Ok(id)
    }

    pub(super) fn search(
        &self,
        records: Vec<Record>,
        filter: &util::rel_path::RelPath,
        query: &str,
        cancelled: &AtomicBool,
    ) -> Result<(Vec<Record>, usize)> {
        let mut matches = Vec::new();
        let mut unreadable = 0;
        let needle = query.to_lowercase();
        let store = self.store()?;
        let active = || self.current() && !cancelled.load(Ordering::Acquire);
        for record in records {
            ensure!(active(), CHANGED);
            let matching = || -> Result<bool> {
                let (_, mut file) = store.header(&record.entry.id)?;
                for item in &record.files {
                    ensure!(active(), CHANGED);
                    // A grouped operation may contain a second file outside
                    // the chosen folder. Its body must not match this search.
                    if !filter.is_empty()
                        && !item.revision_paths().any(|name| {
                            util::rel_path::RelPath::from_unix_str(name)
                                .is_ok_and(|path| path.starts_with(filter))
                        })
                    {
                        file.seek_relative(item.before_len as i64)?;
                        continue;
                    }
                    if item
                        .revision_paths()
                        .any(|name| name.to_lowercase().contains(&needle))
                        || item
                            .read_before(&mut file)?
                            .to_lowercase()
                            .contains(&needle)
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            match matching() {
                Ok(true) => matches.push(record),
                Ok(false) => {}
                Err(error)
                    if error.to_string() == INVALID
                        || error
                            .downcast_ref::<io::Error>()
                            .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof) =>
                {
                    unreadable += 1
                }
                Err(error) => return Err(error),
            }
        }
        ensure!(active(), CHANGED);
        Ok((matches, unreadable))
    }

    pub fn listing(&self) -> Result<(Vec<Record>, usize)> {
        let store = self.store()?;
        let records = store.history()?;
        let unreadable = store.ids()?.len().saturating_sub(records.len());
        Ok((records, unreadable))
    }

    pub fn list(&self) -> Result<Vec<Record>> {
        self.store()?.history()
    }

    pub fn remove(&self, ids: Option<Vec<String>>) -> Result<()> {
        let store = self.store()?;
        let ids = match ids {
            Some(ids) => ids,
            None => store.ids()?,
        };
        for id in ids {
            ensure!(self.current(), CHANGED);
            store.remove(&id)?;
        }
        #[cfg(unix)]
        store.handle.sync_all()?;
        Ok(())
    }

    pub fn record(&self, id: &str) -> Result<Record> {
        ensure!(valid_id(id), INVALID);
        self.list()?
            .into_iter()
            .find(|record| record.entry.id == id)
            .context("Local history operation has expired")
    }

    #[cfg(test)]
    pub fn preview(
        &self,
        id: &str,
        documents: Vec<Option<(String, bool)>>,
    ) -> Result<(Vec<HistoryChange>, Vec<usize>)> {
        self.preview_checked(id, None, documents)
    }

    pub(super) fn preview_record(
        &self,
        record: &Record,
        documents: Vec<Option<(String, bool)>>,
    ) -> Result<(Vec<HistoryChange>, Vec<usize>)> {
        self.preview_checked(&record.entry.id, Some(record), documents)
    }

    fn preview_checked(
        &self,
        id: &str,
        expected: Option<&Record>,
        documents: Vec<Option<(String, bool)>>,
    ) -> Result<(Vec<HistoryChange>, Vec<usize>)> {
        ensure!(valid_id(id), INVALID);
        let store = self.store()?;
        let record = store
            .history()?
            .into_iter()
            .find(|record| record.entry.id == id)
            .context(CHANGED)?;
        ensure!(expected.is_none_or(|approved| approved == &record), CHANGED);
        ensure!(
            record.files.len() == documents.len()
                && now()?.saturating_sub(record.entry.timestamp) <= MAX_AGE.as_millis() as u64,
            INVALID
        );
        store.verify_chain(&record, self)?;
        let (_, mut file) = store.header(id)?;
        let mut changes = Vec::new();
        let mut conflicts = Vec::new();
        let mut total = 0;
        for (index, (item, document)) in record.files.iter().zip(documents).enumerate() {
            ensure!(self.current(), CHANGED);
            let mut conflict = item.disconnected;
            let mut after = String::new();
            if item.old != item.new
                && let Some(old) = &item.old
                && let Some((text, _)) = self.source(old)?
            {
                conflict = true;
                if item.new.is_none() {
                    after = text;
                }
            }
            if item.new.is_none()
                && let Some(last) = item.chain.last()
                && Some(last.path.as_ref()) != item.old.as_deref()
                && let Some((text, _)) = self.source(&last.path)?
            {
                conflict = true;
                after = text;
            }
            if let Some(new) = &item.new {
                let disk = self.source(new)?;
                if let Some((text, fingerprint)) = disk {
                    conflict |= !item.accepts(record.entry.source, &text, &fingerprint);
                    after = if record.entry.saved {
                        text
                    } else {
                        text.replace("\r\n", "\n").replace('\r', "\n")
                    };
                } else {
                    conflict = true;
                }
                if let Some((text, dirty)) = document {
                    ensure!(text_allowed(&text), UNSAFE);
                    if !record.entry.saved {
                        after = text;
                    } else if dirty {
                        // Show the user's live edits without ever treating them
                        // as a verified disk version for a restore.
                        after = text;
                        conflict = true;
                    } else {
                        conflict |= after.replace("\r\n", "\n").replace('\r', "\n") != text;
                    }
                }
                conflict |= digest(after.as_bytes()) != item.after_digest;
            }
            total += item.before_len.max(after.len());
            ensure!(total <= GROUP_LIMIT, "Local history operation is too large");
            if conflict {
                conflicts.push(index);
            }
            changes.push(HistoryChange {
                old_path: item.old.as_ref().map(|path| self.root.join(path)),
                new_path: item.new.as_ref().map(|path| self.root.join(path)),
                before: item.read_before(&mut file)?,
                after,
            });
        }
        ensure!(
            self.current() && self.root_identity()? == store.key,
            CHANGED
        );
        Ok((changes, conflicts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn storage(cx: &mut TestAppContext) -> (tempfile::TempDir, Scope) {
        let temp = tempfile::tempdir().expect("test folder");
        let parent = temp.path().canonicalize().expect("canonical test folder");
        let root = parent.join("worktree");
        fs::create_dir(&root).expect("project root");
        let inode = identity(&open(&root, true).expect("directory"), false)
            .expect("identity")
            .inode;
        let scope = Scope {
            root: root.clone().into(),
            filesystem: ::fs::RealFs::new(None, cx.executor()),
            inode,
            data: parent.join("data"),
            excluded: vec![root.into()],
            generation: Arc::new(AtomicU64::new(0)),
            epoch: 0,
        };
        (temp, scope)
    }

    fn edit(scope: &Scope, file: &str) -> HistoryChange {
        let path = scope.root.join(file);
        HistoryChange {
            old_path: Some(path.clone()),
            new_path: Some(path),
            before: "original".to_owned(),
            after: "current".to_owned(),
        }
    }

    fn write_fixture(store: &Store, header: &[u8], body: &[u8]) -> String {
        let id = digest(header);
        let mut staged = tempfile::NamedTempFile::new_in(&store.directory).expect("private file");
        staged
            .write_all(&(header.len() as u32).to_le_bytes())
            .expect("size");
        staged.write_all(header).expect("header");
        staged.write_all(body).expect("body");
        staged
            .persist_noclobber(store.path(&id).expect("path"))
            .expect("publish");
        id
    }

    fn disk_change(
        scope: &Scope,
        source: HistorySource,
        old: Option<&str>,
        new: Option<(&str, &str)>,
    ) -> Prepared {
        let (before, fingerprint) = match old {
            Some(name) => {
                let (text, fingerprint) = scope.source(name).expect("read").expect("source");
                (text, Some(fingerprint))
            }
            None => (String::new(), None),
        };
        let old_path = old.map(|name| scope.root.join(name));
        let new_path = new.map(|(name, _)| scope.root.join(name));
        let after = new.map_or("", |(_, text)| text);
        match (&old_path, &new_path) {
            (Some(from), Some(to)) if from != to => {
                fs::rename(from, to).expect("move");
                assert_eq!(before, after);
            }
            (_, Some(to)) => fs::write(to, after).expect("save"),
            (Some(from), None) => fs::remove_file(from).expect("delete"),
            _ => panic!("no file to change"),
        }
        scope
            .prepare_disk(
                source,
                vec![HistoryChange {
                    old_path,
                    new_path,
                    before,
                    after: after.to_owned(),
                }],
                vec![fingerprint],
            )
            .expect("verified disk operation")
    }

    #[gpui::test]
    fn disk_chain_is_ordered_across_moves_and_requires_every_link(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let original = "a.txt";
        let moved = "b.txt";
        let final_name = "c.txt";
        fs::write(scope.root.join(original), "one\r\n").expect("input");
        let timestamp = now().expect("clock");
        let publish = |source, from: &str, to: &str, text: &str| {
            let mut prepared = disk_change(&scope, source, Some(from), Some((to, text)));
            prepared.manifest.timestamp = timestamp;
            scope.publish(prepared).expect("publish")
        };
        let first = publish(HistorySource::Save, original, original, "two\r\n");
        let early = scope.record(&first).expect("initial preview");
        let second = publish(HistorySource::Rename, original, moved, "two\r\n");
        publish(HistorySource::Rename, moved, final_name, "two\r\n");
        let last = publish(HistorySource::Save, final_name, final_name, "three\r\n");
        let (history, unreadable) = scope.listing().expect("reload");
        assert_eq!(unreadable, 0);
        assert_eq!(history.len(), 4);
        assert!(history.iter().all(|record| record.entry.saved));
        assert_eq!(history.first().expect("newest").entry.id, last);
        assert!(history.windows(2).all(|pair| {
            let [newer, older] = pair else { return false };
            newer.entry.timestamp > older.entry.timestamp
        }));
        let record = scope.record(&first).expect("historical preview");
        assert!(history.last() == Some(&record));
        assert_eq!(
            record.paths().collect::<BTreeSet<_>>(),
            BTreeSet::from([original, moved, final_name])
        );
        assert!(scope.preview_record(&early, vec![None]).is_err());
        let (changes, conflicts) = scope
            .preview_record(&record, vec![Some(("three\n".to_owned(), false))])
            .expect("current preview");
        assert!(conflicts.is_empty());
        let change = changes.first().expect("file");
        assert_eq!(change.old_path, Some(scope.root.join(original)));
        assert_eq!(change.new_path, Some(scope.root.join(final_name)));
        assert_eq!(change.before, "one\r\n");
        assert_eq!(change.after, "three\r\n");
        assert_eq!(
            scope
                .preview_record(&record, vec![Some(("three\n".to_owned(), true))])
                .expect("dirty document")
                .1,
            [0]
        );
        scope.remove(Some(vec![second])).expect("lose one link");
        assert!(scope.preview_record(&record, vec![None]).is_err());
        assert_eq!(scope.preview(&first, vec![None]).expect("gap").1, [0]);
    }

    #[gpui::test]
    fn disk_publication_requires_real_preimages_and_an_unchanged_postimage(
        cx: &mut TestAppContext,
    ) {
        let (_temp, scope) = storage(cx);
        let name = "item.txt";
        let path = scope.root.join(name);
        fs::write(&path, "original").expect("input");
        let (_, before) = scope.source(name).expect("read").expect("input");
        fs::write(&path, "current").expect("save");
        let change = edit(&scope, name);
        assert!(
            scope
                .prepare(HistorySource::Save, vec![change.clone()])
                .is_err()
        );
        assert!(
            scope
                .prepare_disk(HistorySource::Save, vec![change.clone()], vec![None])
                .is_err()
        );
        let mut invalid = change.clone();
        invalid.before = "invented".to_owned();
        assert!(
            scope
                .prepare_disk(
                    HistorySource::Save,
                    vec![invalid],
                    vec![Some(before.clone())]
                )
                .is_err()
        );
        let prepared = scope
            .prepare_disk(
                HistorySource::Save,
                vec![change.clone()],
                vec![Some(before.clone())],
            )
            .expect("valid pair");
        fs::rename(&path, scope.root.join("old")).expect("move");
        fs::write(&path, "current").expect("replacement");
        assert!(
            scope
                .prepare_disk(HistorySource::Save, vec![change], vec![Some(before)])
                .is_err()
        );
        assert!(scope.publish(prepared).is_err());
        assert!(scope.list().expect("empty").is_empty());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn disk_permissions_are_retained_and_changes_invalidate_the_preview(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        let (_temp, scope) = storage(cx);
        let name = "tool";
        let path = scope.root.join(name);
        fs::write(&path, "one").expect("input");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).expect("executable");
        let change = disk_change(&scope, HistorySource::Save, Some(name), Some((name, "two")));
        let id = scope.publish(change).expect("record");
        let record = scope.record(&id).expect("reopen");
        let item = record.files.first().expect("file");
        assert_eq!(item.before_disk().and_then(Fingerprint::mode), Some(0o751));
        assert_eq!(item.after_disk().and_then(Fingerprint::mode), Some(0o751));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("new mode");
        assert_eq!(
            scope
                .preview_record(&record, vec![None])
                .expect("conflict")
                .1,
            [0]
        );
    }

    #[gpui::test]
    fn an_unchanged_save_requires_approval_for_the_entire_original_group(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let mut before = Vec::new();
        let mut changes = Vec::new();
        for name in ["one", "two"] {
            let path = scope.root.join(name);
            fs::write(&path, "original").expect("input");
            before.push(Some(scope.source(name).expect("read").expect("input").1));
            fs::write(&path, "current").expect("change");
            changes.push(edit(&scope, name));
        }
        let prepared = scope
            .prepare_disk(HistorySource::Restore, changes, before)
            .expect("group");
        let original = scope.publish(prepared).expect("publish");
        let name = "one";
        let fingerprint = || scope.source(name).expect("read").expect("file").1;
        let before = fingerprint();
        File::options()
            .write(true)
            .open(scope.root.join(name))
            .expect("file")
            .set_modified(SystemTime::now() + Duration::from_secs(10))
            .expect("save");
        let after = fingerprint();
        let approved = scope
            .record_to_refresh(name, &before)
            .expect("load")
            .expect("group");
        assert_eq!(
            approved.paths().collect::<BTreeSet<_>>(),
            BTreeSet::from(["one", "two"])
        );
        let mut partial = approved.clone();
        partial.files.truncate(1);
        assert!(
            scope
                .refresh_saved_checked(name, &before, &after, &partial)
                .is_err()
        );
        assert!(scope.record(&original).is_ok());
        scope
            .refresh_saved_checked(name, &before, &after, &approved)
            .expect("whole group");
        assert!(
            scope
                .refresh_saved_checked(name, &before, &after, &approved)
                .is_err()
        );
        let history = scope.list().expect("refreshed");
        let [refreshed] = history.as_slice() else {
            panic!("one group")
        };
        assert_eq!(refreshed.entry.file_count, 2);
        assert!(
            scope
                .preview_record(refreshed, vec![None; 2])
                .expect("approved")
                .1
                .is_empty()
        );
    }

    #[gpui::test]
    fn interrupted_unchanged_save_only_removes_a_verified_duplicate(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let name = "one";
        let path = scope.root.join(name);
        fs::write(&path, "original").expect("input");
        let saved = disk_change(
            &scope,
            HistorySource::Save,
            Some(name),
            Some((name, "current")),
        );
        let id = scope.publish(saved).expect("save");
        let original = scope.store().expect("store").path(&id).expect("path");
        let old_bytes = fs::read(&original).expect("original record");
        let fingerprint = || scope.source(name).expect("read").expect("file").1;
        let before = fingerprint();
        File::options()
            .write(true)
            .open(&path)
            .expect("file")
            .set_modified(SystemTime::now() + Duration::from_secs(10))
            .expect("touch");
        scope
            .refresh_saved(name, &before, &fingerprint())
            .expect("unchanged save");
        let repeated = scope.list().expect("refreshed").pop().expect("new record");
        let replacement = scope
            .store()
            .expect("store")
            .path(&repeated.entry.id)
            .expect("path");
        let interrupted = || {
            let mut staged = tempfile::NamedTempFile::new_in(original.parent().expect("partition"))
                .expect("private");
            staged.write_all(&old_bytes).expect("old bytes");
            staged
                .persist_noclobber(&original)
                .expect("interrupted before unlink");
        };
        interrupted();
        let (records, unreadable) = scope.listing().expect("recover");
        assert_eq!(unreadable, 0);
        assert!(records.as_slice() == std::slice::from_ref(&repeated));
        assert!(!original.exists());
        assert!(
            scope
                .preview_record(&repeated, vec![None])
                .expect("recovered")
                .1
                .is_empty()
        );
        interrupted();
        let mut damaged = fs::read(&replacement).expect("new record");
        *damaged.last_mut().expect("body") ^= 1;
        fs::write(&replacement, damaged).expect("damage replacement");
        scope.list().expect("check both records");
        assert_eq!(fs::read(original).expect("preserved original"), old_bytes);
    }

    #[gpui::test]
    fn a_replacement_claim_cannot_remove_an_unrelated_revision(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let prepare = |name: &str| {
            fs::write(scope.root.join(name), "original").expect("input");
            disk_change(
                &scope,
                HistorySource::Save,
                Some(name),
                Some((name, "current")),
            )
        };
        let original_id = scope.publish(prepare("one")).expect("save");
        let original = scope.record(&original_id).expect("record");
        let mut claim = prepare("two").manifest;
        claim.nonce = original.nonce.clone();
        claim.timestamp = original.entry.timestamp;
        claim.replaces = Some(original_id.clone());
        let store = scope.store().expect("store");
        let other_path = write_fixture(
            &store,
            &serde_json::to_vec(&claim).expect("other path"),
            b"original",
        );
        claim.files = original.files;
        claim.nonce = format!("{:032x}", rand::random::<u128>());
        let file = claim.files.first_mut().expect("file");
        file.disk.as_mut().expect("saved file").modified += Duration::from_secs(1);
        let other_operation = write_fixture(
            &store,
            &serde_json::to_vec(&claim).expect("other operation"),
            b"original",
        );
        drop(store);
        let ids = scope
            .list()
            .expect("reload")
            .into_iter()
            .map(|record| record.entry.id)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            ids,
            BTreeSet::from([original_id, other_path, other_operation])
        );
    }

    #[gpui::test]
    fn disk_chain_rejects_replacements_even_after_a_known_save(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let name = "item.txt";
        let path = scope.root.join(name);
        let save = |source, after: &str| {
            scope
                .publish(disk_change(&scope, source, Some(name), Some((name, after))))
                .expect("publish")
        };
        fs::write(&path, "one").expect("input");
        let first = save(HistorySource::Save, "two");
        let second = save(HistorySource::Save, "three");
        let undo = save(HistorySource::Restore, "one");
        let (changes, conflicts) = scope.preview(&undo, vec![None]).expect("undo");
        assert!(conflicts.is_empty());
        assert_eq!(changes.first().expect("change").before, "three");
        assert!(
            scope
                .preview(&second, vec![None])
                .expect("chain")
                .1
                .is_empty()
        );
        fs::rename(&path, scope.root.join("retired")).expect("old inode");
        fs::write(&path, "one").expect("same bytes, different file");
        let latest = save(HistorySource::Save, "four");
        for id in [first, second, undo] {
            let (changes, conflicts) = scope.preview(&id, vec![None]).expect("replacement");
            assert_eq!(conflicts, [0]);
            assert_eq!(changes.first().expect("current").after, "four");
        }
        assert!(
            scope
                .preview(&latest, vec![None])
                .expect("new file")
                .1
                .is_empty()
        );
    }

    #[gpui::test]
    fn a_damaged_intermediate_revision_cannot_authorize_an_older_restore(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let name = "file";
        fs::write(scope.root.join(name), "one").expect("input");
        let save = |text: &str| {
            let prepared = disk_change(&scope, HistorySource::Save, Some(name), Some((name, text)));
            scope.publish(prepared).expect("save")
        };
        let first = save("two");
        let middle = save("three");
        let last = save("four");
        let record = scope.record(&first).expect("oldest");
        assert!(
            scope
                .preview_record(&record, vec![None])
                .expect("intact")
                .1
                .is_empty()
        );
        let path = scope.store().expect("store").path(&middle).expect("record");
        let mut bytes = fs::read(&path).expect("record");
        *bytes.last_mut().expect("body") ^= 1;
        fs::write(path, bytes).expect("damage one body");
        assert!(scope.preview_record(&record, vec![None]).is_err());
        assert!(
            scope
                .preview(&last, vec![None])
                .expect("independent")
                .1
                .is_empty()
        );
    }

    #[gpui::test]
    fn a_renamed_then_deleted_file_requires_both_paths_to_remain_vacant(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let old = "source";
        let new = "destination";
        fs::write(scope.root.join(old), "one").expect("input");
        let moved = disk_change(&scope, HistorySource::Rename, Some(old), Some((new, "one")));
        let id = scope.publish(moved).expect("move");
        scope
            .publish(disk_change(&scope, HistorySource::Delete, Some(new), None))
            .expect("delete");
        let (changes, conflicts) = scope.preview(&id, vec![None]).expect("vacant");
        assert!(conflicts.is_empty());
        let change = changes.first().expect("file");
        assert_eq!(change.old_path, Some(scope.root.join(old)));
        assert_eq!(change.new_path, None);
        for name in [old, new] {
            let path = scope.root.join(name);
            fs::write(&path, "new occupant").expect("recreate");
            let (changes, conflicts) = scope.preview(&id, vec![None]).expect("occupied");
            assert_eq!(conflicts, [0]);
            assert_eq!(changes.first().expect("current").after, "new occupant");
            fs::remove_file(path).expect("clear");
        }
    }

    #[gpui::test]
    fn only_an_observed_unchanged_save_can_refresh_the_last_fingerprint(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let name = "a.txt";
        let path = scope.root.join(name);
        let fingerprint = || scope.source(name).expect("read").expect("input").1;
        let touch = |offset: u64| {
            let time = SystemTime::now() + Duration::from_secs(10 + offset);
            File::options()
                .write(true)
                .open(&path)
                .expect("file")
                .set_modified(time)
                .expect("touch");
            fingerprint()
        };
        fs::write(&path, "one").expect("input");
        let initial = fingerprint();
        scope
            .refresh_saved(name, &initial, &touch(0))
            .expect("empty history");
        assert!(!scope.data.exists());
        assert!(scope.list().expect("empty").is_empty());
        let first = scope
            .publish(disk_change(
                &scope,
                HistorySource::Save,
                Some(name),
                Some((name, "two")),
            ))
            .expect("first");
        let stale = scope.record(&first).expect("preview");
        let before = fingerprint();
        let after = touch(1);
        assert_eq!(
            scope.preview(&first, vec![None]).expect("unproven mtime").1,
            [0]
        );
        scope
            .refresh_saved(name, &before, &after)
            .expect("observed no-op");
        let history = scope.list().expect("reload");
        assert_eq!(history.len(), 1);
        let latest = history.first().expect("new proof");
        assert_eq!(latest.entry.timestamp, stale.entry.timestamp);
        assert!(scope.preview_record(&stale, vec![None]).is_err());
        scope
            .publish(disk_change(
                &scope,
                HistorySource::Save,
                Some(name),
                Some((name, "three")),
            ))
            .expect("second");
        let id = &latest.entry.id;
        assert!(scope.preview(id, vec![None]).expect("joined").1.is_empty());
        let external = touch(2);
        scope
            .refresh_saved(name, &external, &touch(3))
            .expect("no matching record");
        assert_eq!(scope.preview(id, vec![None]).expect("gap").1, [0]);
    }

    #[gpui::test]
    fn missing_ancestors_and_recreated_paths_do_not_authorize_an_overwrite(
        cx: &mut TestAppContext,
    ) {
        let (_temp, scope) = storage(cx);
        let name = "folder/sub/entry";
        let path = scope.root.join(name);
        let directory = scope.root.join("folder");
        assert!(scope.source(name).expect("missing ancestors").is_none());
        fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        let created = scope
            .publish(disk_change(
                &scope,
                HistorySource::Create,
                None,
                Some((name, "one")),
            ))
            .expect("new file");
        let deletion = disk_change(&scope, HistorySource::Delete, Some(name), None);
        fs::remove_dir_all(&directory).expect("removed whole folder");
        let deleted = scope.publish(deletion).expect("deleted file");
        assert!(
            scope
                .preview(&deleted, vec![None])
                .expect("vacant")
                .1
                .is_empty()
        );
        assert_eq!(
            scope.preview(&created, vec![None]).expect("missing file").1,
            [0]
        );
        fs::write(&directory, "occupied").expect("not a directory");
        assert!(scope.source(name).is_err());
        fs::remove_file(&directory).expect("clear fixture");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&scope.root, &directory).expect("redirected ancestor");
            assert!(scope.source(name).is_err());
            fs::remove_file(&directory).expect("unlink");
            fs::create_dir(&directory).expect("folder");
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).expect("deny");
            assert!(scope.source(name).is_err());
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("allow");
        }
        fs::create_dir_all(path.parent().expect("parent")).expect("restore folders");
        let restored = scope
            .publish(disk_change(
                &scope,
                HistorySource::Restore,
                None,
                Some((name, "occupant")),
            ))
            .expect("new occupant");
        let (current, conflicts) = scope.preview(&deleted, vec![None]).expect("occupied");
        assert_eq!(conflicts, [0]);
        assert_eq!(current.first().expect("file").after, "occupant");
        assert!(
            scope
                .preview(&restored, vec![None])
                .expect("reverse creation")
                .1
                .is_empty()
        );
    }

    #[gpui::test]
    fn original_v1_manifests_preserve_editor_and_saved_semantics(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let name = "file";
        fs::write(scope.root.join(name), "current").expect("input");
        let (_, disk) = scope.source(name).expect("read").expect("file");
        for source in [
            HistorySource::Replace,
            HistorySource::Agent,
            HistorySource::Java,
        ] {
            let store = scope.store().expect("store");
            let header = serde_json::to_vec(&serde_json::json!({
                "version": 1, "key": store.key, "timestamp": now().expect("clock"),
                "source": source, "nonce": "0".repeat(32),
                "files": [{
                    "old": name, "new": name, "before_len": 8,
                    "before_digest": digest(b"original"), "after_digest": digest(b"current"),
                    "disk": disk,
                }]
            }))
            .expect("legacy header");
            let id = write_fixture(&store, &header, b"original");
            drop(store);
            let record = scope.record(&id).expect("v1 record");
            assert_eq!(record.entry.saved, source == HistorySource::Java);
            let (changes, conflicts) = scope
                .preview_record(&record, vec![None])
                .expect("legacy preview");
            assert!(conflicts.is_empty());
            assert!(changes == [edit(&scope, name)]);
        }
    }

    #[gpui::test]
    fn changed_disk_identity_and_same_length_edits_cannot_reuse_history(cx: &mut TestAppContext) {
        let (_temp, mut scope) = storage(cx);
        let path = scope.root.join("item.txt");
        fs::write(&path, "current").expect("original");
        let prepare = |scope: &Scope| {
            scope
                .prepare(HistorySource::Java, vec![edit(scope, "item.txt")])
                .expect("prepare")
        };
        let prepared = prepare(&scope);
        fs::write(&path, "altered").expect("concurrent edit");
        assert!(scope.publish(prepared).is_err());
        assert!(scope.list().expect("no partial history").is_empty());
        fs::write(&path, "current").expect("reset fixture");
        let id = scope.publish(prepare(&scope)).expect("publish");
        let stored = scope.store().expect("store").path(&id).expect("file");
        let bytes = fs::read(&stored).expect("record");
        assert!(
            !bytes
                .windows(b"before_disk".len())
                .any(|part| part == b"before_disk")
        );
        assert!(!bytes.windows(7).any(|part| part == b"current"));
        assert!(bytes.ends_with(b"original"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(stored.metadata().expect("permissions").mode() & 0o077, 0);
            assert_eq!(
                stored
                    .parent()
                    .expect("partition")
                    .metadata()
                    .expect("directory")
                    .mode()
                    & 0o077,
                0
            );
        }
        fs::write(&path, "altered").expect("external edit");
        assert_eq!(scope.preview(&id, vec![None]).expect("conflict").1, [0]);
        fs::rename(&path, scope.root.join("previous")).expect("move");
        fs::write(&path, "current").expect("new inode");
        assert_eq!(scope.preview(&id, vec![None]).expect("conflict").1, [0]);
        let moved = scope.root.with_file_name("previous-root");
        fs::rename(&scope.root, &moved).expect("move original root");
        fs::create_dir(&scope.root).expect("replacement root");
        #[cfg(unix)]
        assert!(scope.list().is_err());
        scope.inode = identity(&open(&scope.root, true).expect("replacement"), false)
            .expect("identity")
            .inode;
        assert!(scope.list().expect("new identity").is_empty());
    }

    #[gpui::test]
    fn journal_groups_moves_create_delete_and_vacancy_checks(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        let mut moved = edit(&scope, "New.java");
        moved.old_path = Some(scope.root.join("Old.java"));
        let mut created = edit(&scope, "Created.java");
        created.old_path = None;
        created.before.clear();
        let mut removed = edit(&scope, "Gone.java");
        removed.new_path = None;
        removed.after.clear();
        for path in ["Created.java", "New.java"] {
            fs::write(scope.root.join(path), "current").expect("target");
        }
        let expected = vec![moved, created, removed];
        let id = scope
            .publish(
                scope
                    .prepare(HistorySource::Java, expected.clone())
                    .expect("prepare"),
            )
            .expect("publish");
        let (changes, conflicts) = scope.preview(&id, vec![None; 3]).expect("preview group");
        assert!(changes == expected && conflicts.is_empty());
        for path in ["Old.java", "Gone.java"] {
            fs::write(scope.root.join(path), "unexpected").expect("new file");
        }
        assert_eq!(
            scope
                .preview(&id, vec![None; 3])
                .expect("preview conflict")
                .1,
            [0, 2]
        );
        scope.remove(None).expect("clear all");
        assert!(scope.list().expect("history").is_empty());
        assert_eq!(
            fs::read_to_string(scope.root.join("New.java")).expect("preserved"),
            "current"
        );
    }

    #[gpui::test]
    fn expired_incompatible_and_interrupted_records_are_not_visible(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        fs::write(scope.root.join("one"), "current").expect("source");
        let prepare = || {
            scope
                .prepare(HistorySource::Java, vec![edit(&scope, "one")])
                .expect("prepare")
        };
        let id = scope.publish(prepare()).expect("publish");
        let mut old = prepare();
        old.manifest.timestamp = 0;
        assert!(scope.publish(old).is_err());
        let mut incompatible = prepare();
        incompatible.manifest.version += 1;
        assert!(scope.publish(incompatible).is_err());
        let store = scope.store().expect("store");
        let file = store.path(&id).expect("record");
        let broken = store.path(&"a".repeat(64)).expect("corrupt record");
        let mut bad = File::create(&broken).expect("broken file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            bad.set_permissions(fs::Permissions::from_mode(0o600))
                .expect("private");
        }
        bad.write_all(b"bad").expect("short header");
        drop(bad);
        let mut pending = tempfile::Builder::new()
            .prefix(".pending-")
            .tempfile_in(&store.directory)
            .expect("staging");
        pending.write_all(b"interrupted").expect("partial group");
        let (handle, pending) = pending.keep().expect("simulate crash");
        drop(handle);
        drop(store);
        assert_eq!(scope.list().expect("history").len(), 1);
        assert!(!pending.exists());
        let mut bytes = fs::read(&file).expect("header");
        *bytes.last_mut().expect("body") ^= 1;
        fs::write(file, bytes).expect("corrupt body");
        assert!(scope.preview(&id, vec![None]).is_err());
        assert_eq!(scope.listing().expect("one invalid header").1, 1);
        scope
            .remove(Some(vec![id]))
            .expect("remove current version");
        let (valid, unreadable) = scope.listing().expect("only invalid header remains");
        assert!(valid.is_empty());
        assert_eq!(unreadable, 1);
        scope.remove(None).expect("explicit clear");
        assert!(!broken.exists());
        let revoked = prepare();
        scope.generation.fetch_add(1, Ordering::AcqRel);
        assert!(scope.publish(revoked).is_err());
    }

    #[gpui::test]
    fn count_and_byte_budgets_evict_complete_groups(cx: &mut TestAppContext) {
        let (_temp, scope) = storage(cx);
        for name in ["one", "two"] {
            fs::write(scope.root.join(name), "current").expect("source");
        }
        let prepare = || {
            scope
                .prepare(
                    HistorySource::Java,
                    vec![edit(&scope, "one"), edit(&scope, "two")],
                )
                .expect("prepare")
        };
        let mut ids = Vec::new();
        let timestamp = now().expect("time");
        for index in 0..=RECORD_LIMIT {
            let mut operation = prepare();
            operation.manifest.timestamp = timestamp + index as u64;
            ids.push(scope.publish(operation).expect("whole group"));
        }
        let history = scope.list().expect("bounded history");
        assert_eq!(history.len(), RECORD_LIMIT);
        assert!(history.iter().all(|record| record.entry.file_count == 2));
        assert!(scope.record(ids.first().expect("first")).is_err());
        let newest = history.first().expect("newest");
        assert_eq!(&newest.entry.id, ids.last().expect("last"));
        let store = scope.store().expect("partition");
        let one = store.prune_to(timestamp, newest.size).expect("byte budget");
        assert_eq!(one.len(), 1);
        assert_eq!(one.first().expect("retained").entry, newest.entry);
        assert_eq!(
            store.ids().expect("remaining"),
            std::slice::from_ref(&newest.entry.id)
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    fn linked_inputs_and_redirected_storage_are_rejected(cx: &mut TestAppContext) {
        use std::os::unix::fs::symlink;
        let (_temp, scope) = storage(cx);
        let source = scope.root.join("source");
        fs::write(&source, "current").expect("file");
        symlink(&source, scope.root.join("alias")).expect("symlink");
        fs::hard_link(&source, scope.root.join("hard")).expect("hard link");
        for path in ["source", "alias", "hard"] {
            assert!(
                scope
                    .prepare(HistorySource::Java, vec![edit(&scope, path)])
                    .is_err()
            );
        }
        fs::create_dir(&scope.data).expect("profile");
        symlink(&scope.root, scope.data.join("local-history")).expect("redirect");
        assert!(scope.list().is_err());
        assert_eq!(fs::read_dir(&scope.root).expect("project").count(), 3);
    }
}
