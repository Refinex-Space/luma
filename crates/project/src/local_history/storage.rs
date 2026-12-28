use super::{HistoryChange, HistoryEntry, HistorySource};
use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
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
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(path) {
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

    fn source(&self, name: &str) -> Result<Option<(String, Fingerprint)>> {
        ensure!(self.current() && safe_name(name), UNSAFE);
        let path = self.root.join(name);
        let mut directory = self.root.to_path_buf();
        for component in Path::new(name).parent().context(UNSAFE)?.components() {
            directory.push(component);
            ensure!(directory.symlink_metadata()?.is_dir(), UNSAFE);
        }
        ensure!(
            SanitizedPath::new(&directory.canonicalize()?).as_path() == directory,
            UNSAFE
        );
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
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
        ensure!(
            self.current()
                && text_allowed(&text)
                && text.len() as u64 == metadata.len()
                && handle.metadata()?.modified()? == modified
                && identity(&open(&path, false)?, false)? == id,
            CHANGED
        );
        let fingerprint = Fingerprint {
            id,
            modified,
            digest: digest(text.as_bytes()),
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
struct Fingerprint {
    id: Identity,
    modified: SystemTime,
    digest: String,
    #[cfg(unix)]
    mode: u32,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Item {
    pub old: Option<String>,
    pub new: Option<String>,
    before_len: usize,
    before_digest: String,
    after_digest: String,
    disk: Option<Fingerprint>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    key: String,
    timestamp: u64,
    source: HistorySource,
    nonce: String,
    files: Vec<Item>,
}

#[derive(Clone)]
pub(super) struct Record {
    pub entry: HistoryEntry,
    pub files: Vec<Item>,
    size: u64,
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
                && !manifest.files.is_empty()
                && manifest.files.len() <= FILE_COUNT,
            INVALID
        );
        let mut total = 0;
        let mut names = BTreeSet::new();
        for item in &manifest.files {
            ensure!(item.old.is_some() || item.new.is_some(), INVALID);
            ensure!(
                manifest.source == HistorySource::Java || item.old == item.new,
                INVALID
            );
            ensure!(
                item.before_len <= FILE_LIMIT
                    && (item.old.is_some() || item.before_len == 0)
                    && item.new.is_some() == item.disk.is_some()
                    && valid_id(&item.before_digest)
                    && valid_id(&item.after_digest),
                INVALID
            );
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
            file_count: manifest.files.len(),
            saved: manifest.source == HistorySource::Java,
        };
        Ok((
            Record {
                entry,
                files: manifest.files,
                size,
            },
            file,
        ))
    }

    fn prune(&self, time: u64) -> Result<Vec<Record>> {
        self.prune_to(time, TOTAL_LIMIT)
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
            if record.entry.timestamp > time.saturating_add(60_000)
                || time.saturating_sub(record.entry.timestamp) > MAX_AGE.as_millis() as u64
            {
                self.remove(&id)?;
            } else {
                entries.push(record);
            }
        }
        entries.sort_unstable_by(|a, b| {
            b.entry
                .timestamp
                .cmp(&a.entry.timestamp)
                .then_with(|| b.entry.id.cmp(&a.entry.id))
        });
        let mut used = 0;
        let mut kept = Vec::new();
        for record in entries {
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
    fn accepts(&self, source: HistorySource, text: &str, actual: &Fingerprint) -> bool {
        let Some(expected) = &self.disk else {
            return false;
        };
        if expected == actual {
            return true;
        }
        // RealFs::save truncates the existing file. A saved editor operation
        // acquires a new mtime and digest, but never a new file identity.
        if source == HistorySource::Java || expected.id != actual.id {
            return false;
        }
        #[cfg(unix)]
        if expected.mode != actual.mode {
            return false;
        }
        digest(text.replace("\r\n", "\n").replace('\r', "\n").as_bytes()) == self.after_digest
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
        ensure!(!changes.is_empty() && changes.len() <= FILE_COUNT, INVALID);
        let key = self.root_identity()?;
        let mut files = Vec::new();
        let mut bodies = Vec::new();
        let mut total = 0;
        let mut names = BTreeSet::new();
        for change in changes {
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
            ensure!(source == HistorySource::Java || old == new, INVALID);
            ensure!(old.is_some() || change.before.is_empty(), INVALID);
            ensure!(new.is_some() || change.after.is_empty(), INVALID);
            if old != new
                && let Some(path) = &old
            {
                ensure!(self.source(path)?.is_none(), CHANGED);
            }
            let disk = if let Some(path) = &new {
                let (text, disk) = self.source(path)?.context(CHANGED)?;
                ensure!(
                    source != HistorySource::Java || text == change.after,
                    CHANGED
                );
                Some(disk)
            } else {
                None
            };
            let item = Item {
                old,
                new,
                disk,
                before_len: change.before.len(),
                before_digest: digest(change.before.as_bytes()),
                after_digest: digest(change.after.as_bytes()),
            };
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
            },
            bodies,
        })
    }

    pub fn publish(&self, prepared: Prepared) -> Result<String> {
        let store = self.store()?;
        ensure!(store.key == prepared.manifest.key, CHANGED);
        let header = serde_json::to_vec(&prepared.manifest)?;
        ensure!(
            header.len() <= HEADER_LIMIT,
            "Local history manifest is too large"
        );
        let id = digest(&header);
        let destination = store.path(&id)?;
        store.prune(now()?)?;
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
        staged.as_file().sync_all()?;
        for file in &prepared.manifest.files {
            if file.old != file.new
                && let Some(old) = &file.old
            {
                ensure!(self.source(old)?.is_none(), CHANGED);
            }
            if let Some(new) = &file.new {
                let (text, current) = self.source(new)?.context(CHANGED)?;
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
        let commit = (|| {
            ensure!(self.current(), CHANGED);
            let entries = store.prune(now()?)?;
            ensure!(entries.iter().any(|record| record.entry.id == id), CHANGED);
            #[cfg(unix)]
            store.handle.sync_all()?;
            ensure!(self.current(), CHANGED);
            anyhow::Ok(())
        })();
        if let Err(error) = commit {
            store.remove(&id)?;
            return Err(error);
        }
        Ok(id)
    }

    pub fn listing(&self) -> Result<(Vec<Record>, usize)> {
        let store = self.store()?;
        let records = store.prune(now()?)?;
        let unreadable = store.ids()?.len().saturating_sub(records.len());
        Ok((records, unreadable))
    }

    pub fn list(&self) -> Result<Vec<Record>> {
        self.store()?.prune(now()?)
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

    pub fn preview(
        &self,
        id: &str,
        documents: Vec<Option<(String, bool)>>,
    ) -> Result<(Vec<HistoryChange>, Vec<usize>)> {
        let store = self.store()?;
        let (record, mut file) = store.header(id)?;
        ensure!(
            record.files.len() == documents.len()
                && now()?.saturating_sub(record.entry.timestamp) <= MAX_AGE.as_millis() as u64,
            INVALID
        );
        let mut changes = Vec::new();
        let mut conflicts = Vec::new();
        let mut total = 0;
        for (index, (item, document)) in record.files.iter().zip(documents).enumerate() {
            ensure!(self.current(), CHANGED);
            let mut conflict = false;
            if item.old != item.new
                && let Some(old) = &item.old
            {
                conflict |= self.source(old)?.is_some();
            }
            let mut after = String::new();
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
                    if record.entry.saved {
                        conflict |=
                            dirty || after.replace("\r\n", "\n").replace('\r', "\n") != text;
                    } else {
                        after = text;
                    }
                }
                conflict |= digest(after.as_bytes()) != item.after_digest;
            }
            total += item.before_len.max(after.len());
            ensure!(total <= GROUP_LIMIT, "Local history operation is too large");
            if conflict {
                conflicts.push(index);
            }
            let mut bytes = vec![0; item.before_len];
            file.read_exact(&mut bytes)?;
            ensure!(digest(&bytes) == item.before_digest, INVALID);
            let before = String::from_utf8(bytes).ok().context(INVALID)?;
            ensure!(text_allowed(&before), UNSAFE);
            changes.push(HistoryChange {
                old_path: item.old.as_ref().map(|path| self.root.join(path)),
                new_path: item.new.as_ref().map(|path| self.root.join(path)),
                before,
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
