use anyhow::{Context as _, Result, bail, ensure};
use fs::{FileSnapshot, Fs, MTime};
use futures::StreamExt as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::Permissions,
    io::Read as _,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Missing,
    File,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Missing,
    Directory(u64),
    File {
        inode: u64,
        mtime: MTime,
        length: u64,
        digest: [u8; 32],
        permissions: Option<Permissions>,
    },
}

impl Entry {
    fn kind(&self) -> Kind {
        match self {
            Self::Missing => Kind::Missing,
            Self::Directory(_) => Kind::Directory,
            Self::File { .. } => Kind::File,
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        matches!(self, Self::File { length, digest, .. }
            if *length == bytes.len() as u64 && *digest == <[u8; 32]>::from(Sha256::digest(bytes)))
    }
}

struct Original {
    entry: Entry,
    empty_directory: bool,
}

enum Undo {
    Move {
        source: PathBuf,
        target: PathBuf,
        entry: Entry,
        backup: bool,
    },
    Create {
        path: PathBuf,
        entry: Option<Entry>,
        backup: Option<PathBuf>,
    },
}

pub(super) struct Journal {
    fs: Arc<dyn Fs>,
    roots: Vec<PathBuf>,
    allowed: Box<dyn Fn(&Path) -> bool>,
    originals: BTreeMap<PathBuf, Original>,
    // Only directories explicitly operated on have a complete subtree in
    // current. An ordinary edit should not enumerate the whole worktree.
    ancestors: BTreeMap<PathBuf, Option<u64>>,
    current: BTreeMap<PathBuf, Entry>,
    backups: BTreeSet<PathBuf>,
    temporary_paths: BTreeSet<PathBuf>,
    undo: Vec<Undo>,
}

impl Journal {
    pub(super) fn new(fs: Arc<dyn Fs>, roots: Vec<PathBuf>) -> Self {
        Self {
            fs,
            roots,
            allowed: Box::new(|_| true),
            originals: BTreeMap::new(),
            ancestors: BTreeMap::new(),
            current: BTreeMap::new(),
            backups: BTreeSet::new(),
            temporary_paths: BTreeSet::new(),
            undo: Vec::new(),
        }
    }

    pub(super) fn set_path_filter(&mut self, allowed: impl Fn(&Path) -> bool + 'static) {
        self.allowed = Box::new(allowed);
    }

    pub(super) fn original_digest(&self, path: &Path) -> Option<[u8; 32]> {
        match &self.originals.get(path)?.entry {
            Entry::File { digest, .. } => Some(*digest),
            Entry::Missing | Entry::Directory(_) => None,
        }
    }

    pub(super) fn matches_original(&self, path: &Path, expected: &[u8]) -> bool {
        self.originals
            .get(path)
            .is_some_and(|original| original.entry.matches(expected))
    }

    pub(super) async fn original_bytes(
        &self,
        path: &Path,
        saved: Option<MTime>,
    ) -> Result<Vec<u8>> {
        let Some(Entry::File {
            inode,
            length,
            mtime,
            ..
        }) = self.originals.get(path).map(|original| &original.entry)
        else {
            bail!("Expected an existing workspace document");
        };
        ensure!(
            Some(*mtime) == saved,
            "Workspace document was modified on disk"
        );
        self.parents(path, false).await?;
        let bytes = if self.fs.is_fake() {
            self.fs.load_bytes(path).await?
        } else {
            let path = path.to_owned();
            let (inode, length) = (*inode, *length);
            smol::unblock(move || {
                let mut bytes = Vec::new();
                open_regular(&path, inode)?
                    .take(length.saturating_add(1))
                    .read_to_end(&mut bytes)?;
                anyhow::Ok(bytes)
            })
            .await?
        };
        ensure!(
            self.matches_original(path, &bytes),
            "Workspace document was modified on disk"
        );
        Ok(bytes)
    }

    pub(super) fn temporary_paths(&self) -> impl Iterator<Item = &Path> {
        self.temporary_paths.iter().map(PathBuf::as_path)
    }

    pub(super) fn initial_tree(&self) -> BTreeSet<PathBuf> {
        self.current
            .iter()
            .filter(|(_, entry)| **entry != Entry::Missing)
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub(super) fn is_empty_directory(&self, path: &Path) -> bool {
        self.originals
            .get(path)
            .is_some_and(|original| original.empty_directory)
    }

    fn observed_entry(&self, path: &Path) -> Option<&Entry> {
        // Observing a directory fixes its entire membership. A later explicit
        // observation of a child cannot adopt a concurrent creation.
        self.current.get(path).or_else(|| {
            self.current
                .contains_key(path.parent()?)
                .then_some(&Entry::Missing)
        })
    }

    pub(super) async fn observe(&mut self, path: &Path) -> Result<Kind> {
        if let Some(original) = self.originals.get(path) {
            return Ok(original.entry.kind());
        }
        ensure!(
            self.undo.is_empty(),
            "Cannot add paths during a workspace edit"
        );
        let parents = self.parents(path, true).await?;
        if let Some((parent, _)) = parents.iter().rev().find(|(_, inode)| inode.is_some())
            && !self.fs.is_path_case_sensitive(parent)
        {
            ensure!(
                !self
                    .originals
                    .keys()
                    .any(|known| known.as_os_str().eq_ignore_ascii_case(path.as_os_str())),
                "Ambiguous workspace edit path: {}",
                path.display()
            );
        }
        self.ancestors.extend(parents);

        let mut pending = vec![path.to_owned()];
        let mut observed = BTreeMap::new();
        while let Some(item) = pending.pop() {
            ensure!(
                (self.allowed)(&item),
                "Restricted workspace edit path: {}",
                item.display()
            );
            let previous = self.observed_entry(&item);
            let entry = read(self.fs.as_ref(), &item, previous)
                .await
                .with_context(|| format!("Cannot inspect {}", item.display()))?;
            if item != path {
                ensure!(
                    entry != Entry::Missing,
                    "Entry disappeared: {}",
                    item.display()
                );
            }
            if let Some(previous) = previous {
                ensure!(
                    *previous == entry,
                    "Changed during preflight: {}",
                    item.display()
                );
            }
            if matches!(entry, Entry::Directory(_)) {
                let mut children = self.fs.read_dir(&item).await?;
                while let Some(child) = children.next().await {
                    pending.push(child?);
                }
            }
            observed.insert(item, entry);
        }
        let entry = observed.get(path).context("Missing workspace edit input")?;
        let kind = entry.kind();
        self.originals.insert(
            path.to_owned(),
            Original {
                entry: entry.clone(),
                empty_directory: kind == Kind::Directory && observed.len() == 1,
            },
        );
        self.current.extend(observed);
        Ok(kind)
    }

    async fn parents(
        &self,
        path: &Path,
        observing: bool,
    ) -> Result<BTreeMap<PathBuf, Option<u64>>> {
        let root = self
            .roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
            .context("Path outside the workspace")?;
        ensure!(
            path.is_absolute()
                && path != root
                && !path.components().any(|part| part == Component::ParentDir),
            "Invalid workspace edit path: {}",
            path.display()
        );
        let parent = path.parent().context("Missing parent")?;
        let mut directories = BTreeMap::new();
        let mut directory = root.clone();
        for part in std::iter::once(None).chain(parent.strip_prefix(root)?.components().map(Some)) {
            if let Some(part) = part {
                directory.push(part);
            }
            let metadata = metadata(self.fs.as_ref(), &directory).await?;
            let expected = match self.observed_entry(&directory) {
                Some(Entry::Directory(inode)) => Some(Some(*inode)),
                Some(Entry::Missing) => Some(None),
                Some(Entry::File { inode, .. }) => {
                    // Preflight can look through a file scheduled for deletion
                    // and recreation as a directory. Publication cannot.
                    ensure!(
                        observing
                            && metadata.is_some_and(|meta| !meta.is_dir && meta.inode == *inode),
                        "Not a directory: {}",
                        directory.display()
                    );
                    break;
                }
                None => self.ancestors.get(&directory).copied(),
            };
            let actual = match metadata {
                Some(meta) => {
                    ensure!(
                        meta.is_dir && (directory != parent || meta.is_writable),
                        "Invalid or read-only parent: {}",
                        directory.display()
                    );
                    Some(meta.inode)
                }
                None => {
                    ensure!(
                        directory != *root,
                        "Missing workspace root: {}",
                        root.display()
                    );
                    None
                }
            };
            ensure!(
                expected == Some(actual) || (observing && expected.is_none()),
                "Workspace edit parent changed: {}",
                directory.display()
            );
            if observing {
                directories.insert(directory.clone(), actual);
            }
        }
        Ok(directories)
    }

    fn entry(&self, path: &Path) -> Result<&Entry> {
        self.current
            .get(path)
            .with_context(|| format!("Unobserved workspace edit path: {}", path.display()))
    }

    fn subtree<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Entry)> {
        self.current
            .range(path.to_owned()..)
            .take_while(move |(item, _)| item.starts_with(path))
    }

    async fn check_entry(&self, path: &Path, expected: &Entry) -> Result<()> {
        let actual = read(self.fs.as_ref(), path, Some(expected)).await?;
        ensure!(
            actual == *expected,
            "Workspace edit path changed: {}",
            path.display()
        );
        if matches!(expected, Entry::Directory(_)) {
            let mut children = self.fs.read_dir(path).await?;
            while let Some(child) = children.next().await {
                let child = child?;
                ensure!(
                    self.current
                        .get(&child)
                        .is_some_and(|entry| *entry != Entry::Missing),
                    "Unexpected workspace edit entry: {}",
                    child.display()
                );
            }
        }
        Ok(())
    }

    async fn check_tree(&self, path: &Path) -> Result<()> {
        let root = self.entry(path)?;
        self.parents(path, false).await?;
        self.check_entry(path, root)
            .await
            .with_context(|| format!("Cannot verify {}", path.display()))?;
        if !matches!(root, Entry::Directory(_)) {
            return Ok(());
        }
        // The parent listing already detects unexpected children. Do not
        // probe every absent path left by an earlier subtree move.
        for (item, entry) in self
            .subtree(path)
            .skip(1)
            .filter(|(_, entry)| **entry != Entry::Missing)
        {
            self.check_entry(item, entry)
                .await
                .with_context(|| format!("Cannot verify {}", item.display()))?;
        }
        Ok(())
    }

    pub(super) async fn verify(&self) -> Result<()> {
        for path in self.current.keys() {
            if !path
                .ancestors()
                .skip(1)
                .any(|parent| self.current.contains_key(parent))
            {
                self.check_tree(path).await?;
            }
        }
        Ok(())
    }

    fn remap(&mut self, from: &Path, to: &Path) {
        let paths = self
            .subtree(from)
            .filter(|(_, entry)| **entry != Entry::Missing)
            .map(|(item, _)| item.clone())
            .collect::<Vec<_>>();
        for path in paths {
            let target = moved_path(&path, from, to);
            if let Some(entry) = self.current.remove(&path) {
                if path == from || self.originals.contains_key(&path) {
                    self.current.insert(path.clone(), Entry::Missing);
                }
                self.current.insert(target.clone(), entry);
            }
            if self.backups.remove(&path) {
                self.temporary_paths.insert(target.clone());
                self.backups.insert(target);
            }
        }
    }

    async fn move_entry(&mut self, from: &Path, to: &Path, backup: bool) -> Result<()> {
        let entry = self.entry(from)?.clone();
        ensure!(
            entry != Entry::Missing && *self.entry(to)? == Entry::Missing,
            "Invalid workspace edit move from {} to {}",
            from.display(),
            to.display()
        );
        self.check_tree(from).await?;
        self.check_tree(to).await?;
        move_exclusive(self.fs.as_ref(), from, to).await?;
        self.undo.push(Undo::Move {
            source: from.to_owned(),
            target: to.to_owned(),
            entry,
            backup,
        });
        self.remap(from, to);
        if backup {
            self.backups.insert(to.to_owned());
        }
        self.check_tree(to).await
    }

    async fn backup(&mut self, path: &Path) -> Result<PathBuf> {
        let backup = temporary_path(path);
        ensure!(
            !self.current.contains_key(&backup),
            "Workspace edit backup name collision"
        );
        self.current.insert(backup.clone(), Entry::Missing);
        self.temporary_paths.insert(backup.clone());
        self.move_entry(path, &backup, true).await?;
        Ok(backup)
    }

    pub(super) async fn create(
        &mut self,
        path: &Path,
        directory: bool,
        overwrite: bool,
    ) -> Result<()> {
        let (permissions, backup) = match self.entry(path)? {
            Entry::Missing => (None, None),
            Entry::Directory(_) if directory && overwrite => return self.check_tree(path).await,
            Entry::File { permissions, .. } if !directory && overwrite => {
                (permissions.clone(), Some(self.backup(path).await?))
            }
            _ => bail!("Workspace edit destination exists: {}", path.display()),
        };
        self.publish(path, directory, Vec::new(), permissions, backup)
            .await
    }

    pub(super) async fn write(&mut self, path: &Path, data: Vec<u8>) -> Result<()> {
        let entry = self.entry(path)?;
        let Entry::File { permissions, .. } = entry else {
            bail!("Expected a workspace edit file: {}", path.display());
        };
        if entry.matches(&data) {
            return self.check_tree(path).await;
        }
        let permissions = permissions.clone();
        let backup = self.backup(path).await?;
        self.publish(path, false, data, permissions, Some(backup))
            .await
    }

    async fn publish(
        &mut self,
        path: &Path,
        directory: bool,
        data: Vec<u8>,
        permissions: Option<Permissions>,
        backup: Option<PathBuf>,
    ) -> Result<()> {
        // First observe the identity under an unpredictable sibling name. A
        // different creator of the public path must never become ours to undo.
        let staged = temporary_path(path);
        ensure!(
            !self.current.contains_key(&staged),
            "Workspace edit staging name collision"
        );
        self.check_tree(path).await?;
        self.temporary_paths.insert(staged.clone());
        let digest: [u8; 32] = Sha256::digest(&data).into();
        if directory {
            self.fs.create_dir_exclusive(&staged).await?;
        } else if data.is_empty() && permissions.is_none() {
            self.fs.create_file(&staged, Default::default()).await?;
        } else {
            self.fs
                .atomic_write_checked(staged.clone(), FileSnapshot::Missing, data)
                .await?;
        }
        self.undo.push(Undo::Create {
            path: staged.clone(),
            entry: None,
            backup,
        });
        let mut entry = read(self.fs.as_ref(), &staged, None).await?;
        match &mut entry {
            Entry::Directory(_) if directory => {}
            Entry::File { digest: actual, .. } if !directory && *actual == digest => {}
            _ => bail!("Workspace edit staging path changed: {}", staged.display()),
        }
        let Some(Undo::Create {
            entry: expected, ..
        }) = self.undo.last_mut()
        else {
            bail!("Missing creation record");
        };
        *expected = Some(entry.clone());
        self.current.insert(staged.clone(), entry.clone());
        if let (
            Some(permissions),
            Entry::File {
                inode,
                permissions: actual,
                ..
            },
        ) = (permissions, &mut entry)
            && actual.as_ref() != Some(&permissions)
        {
            let temporary = staged.clone();
            let inode = *inode;
            *actual = Some(permissions.clone());
            smol::unblock(move || {
                let file = open_regular(&temporary, inode)?;
                file.set_permissions(permissions)?;
                anyhow::Ok(())
            })
            .await?;
            *expected = Some(entry.clone());
            self.current.insert(staged.clone(), entry);
        }
        self.check_tree(&staged).await?;
        self.check_tree(path).await?;
        move_exclusive(self.fs.as_ref(), &staged, path).await?;
        if let Some(Undo::Create {
            path: published, ..
        }) = self.undo.last_mut()
        {
            *published = path.to_owned();
        }
        self.remap(&staged, path);
        self.current.remove(&staged);
        self.check_tree(path).await
    }

    fn has_children(&self, path: &Path) -> bool {
        self.subtree(path).any(|(item, entry)| {
            item.parent() == Some(path) && *entry != Entry::Missing && !self.backups.contains(item)
        })
    }

    pub(super) async fn rename(&mut self, from: &Path, to: &Path, overwrite: bool) -> Result<()> {
        let source = self.entry(from)?.kind();
        ensure!(
            source != Kind::Missing,
            "Missing workspace edit source: {}",
            from.display()
        );
        if from == to {
            return self.check_tree(from).await;
        }
        ensure!(
            !from.starts_with(to) && !to.starts_with(from),
            "Overlapping workspace edit paths"
        );
        if source == Kind::Directory {
            for (item, entry) in self.subtree(from) {
                if *entry == Entry::Missing
                    || item.ancestors().any(|parent| self.backups.contains(parent))
                {
                    continue;
                }
                let destination = moved_path(item, from, to);
                ensure!(
                    (self.allowed)(&destination),
                    "Restricted workspace edit destination: {}",
                    destination.display()
                );
            }
        }
        let target = self.entry(to)?.kind();
        if target != Kind::Missing {
            ensure!(
                overwrite
                    && source == target
                    && self.entry(from)? != self.entry(to)?
                    && !self.has_children(to),
                "Cannot overwrite workspace edit destination: {}",
                to.display()
            );
            self.check_tree(from).await?;
            self.backup(to).await?;
        }
        self.move_entry(from, to, false).await
    }

    pub(super) async fn delete(&mut self, path: &Path, recursive: bool) -> Result<()> {
        ensure!(
            recursive || !self.has_children(path),
            "Directory is not empty: {}",
            path.display()
        );
        self.backup(path).await?;
        Ok(())
    }

    async fn remove(&mut self, path: &Path, expected: &Entry) -> Result<()> {
        ensure!(
            self.entry(path)? == expected,
            "Recovery identity changed: {}",
            path.display()
        );
        self.parents(path, false).await?;
        self.check_entry(path, expected).await?;
        match expected {
            Entry::Missing => bail!("Missing workspace edit recovery file: {}", path.display()),
            Entry::File { .. } => self.fs.remove_file(path, Default::default()).await?,
            Entry::Directory(_) => self.fs.remove_dir(path, Default::default()).await?,
        }
        self.current.insert(path.to_owned(), Entry::Missing);
        self.backups.remove(path);
        Ok(())
    }

    async fn reverse(&mut self, step: Undo) -> Result<()> {
        match step {
            Undo::Move {
                source,
                target,
                entry,
                backup,
            } => {
                ensure!(
                    self.entry(&target)? == &entry && *self.entry(&source)? == Entry::Missing,
                    "Cannot move {} back to {}",
                    target.display(),
                    source.display()
                );
                self.check_tree(&target).await?;
                self.check_tree(&source).await?;
                move_exclusive(self.fs.as_ref(), &target, &source).await?;
                if backup {
                    self.backups.remove(&target);
                }
                self.remap(&target, &source);
                self.check_tree(&source).await?;
            }
            Undo::Create {
                path,
                entry,
                backup,
            } => {
                if let Some(backup) = backup {
                    // If the saved original is lost, retain the published copy.
                    self.check_tree(&backup).await?;
                }
                let expected = entry.with_context(|| {
                    format!("Unverified workspace edit copy: {}", path.display())
                })?;
                self.remove(&path, &expected).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn rollback(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        while let Some(step) = self.undo.pop() {
            let operation = match &step {
                Undo::Move { source, target, .. } => {
                    format!("Restore {} from {}", source.display(), target.display())
                }
                Undo::Create { path, .. } => format!("Remove {}", path.display()),
            };
            if let Err(error) = self.reverse(step).await {
                errors.push(format!("{operation}: {error:#}"));
            }
        }
        if !errors.is_empty() {
            for backup in &self.backups {
                errors.push(format!("Check recovery copy at {}", backup.display()));
            }
            bail!("Workspace edit recovery incomplete: {}", errors.join(", "));
        }
        Ok(())
    }

    pub(super) async fn finish(&mut self) -> Result<()> {
        self.undo.clear();
        let mut errors = Vec::new();
        for backup in self.backups.clone() {
            if !self.backups.contains(&backup)
                || backup
                    .ancestors()
                    .skip(1)
                    .any(|parent| self.backups.contains(parent))
            {
                continue;
            }
            // Verify the entire manifest before deleting the first entry. Even
            // then each removal must be checked and non-recursive, as another
            // process can still add a child during cleanup.
            let cleanup = async {
                if let Entry::File { .. } = self.entry(&backup)? {
                    return self.remove(&backup, &self.entry(&backup)?.clone()).await;
                }
                self.check_tree(&backup).await?;
                let paths = self
                    .subtree(&backup)
                    .filter(|(_, entry)| **entry != Entry::Missing)
                    .map(|(path, entry)| (path.clone(), entry.clone()))
                    .collect::<Vec<_>>();
                for (path, entry) in paths.into_iter().rev() {
                    self.remove(&path, &entry).await?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = cleanup {
                errors.push(format!("{}: {error:#}", backup.display()));
            }
        }
        ensure!(
            errors.is_empty(),
            "Check workspace edit backups: {}",
            errors.join(", ")
        );
        Ok(())
    }
}

fn moved_path(item: &Path, from: &Path, to: &Path) -> PathBuf {
    let mut destination = to.to_owned();
    destination.extend(item.components().skip(from.components().count()));
    destination
}

fn temporary_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".luma-workspace-edit-{:032x}",
        rand::random::<u128>()
    ))
}

async fn move_exclusive(fs: &dyn Fs, from: &Path, to: &Path) -> Result<()> {
    // Fs::rename has a check-then-rename fallback on filesystems without
    // exclusive moves. Here an unsupported move must leave the target alone.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if !fs.is_fake() {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let from = from.to_owned();
        let to = to.to_owned();
        smol::unblock(move || renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)).await?;
        return Ok(());
    }
    fs.rename(from, to, Default::default()).await
}

async fn metadata(fs: &dyn Fs, path: &Path) -> Result<Option<fs::Metadata>> {
    let metadata = fs.metadata(path).await?;
    // FakeFs follows dangling links and reports absence via metadata.
    ensure!(
        !metadata.is_some_and(|meta| meta.is_symlink || meta.is_fifo)
            && !(metadata.is_none()
                && fs.is_fake()
                && matches!(fs.is_symlink(path).await, Ok(true))),
        "Unsupported linked or special workspace edit path: {}",
        path.display()
    );
    Ok(metadata)
}

fn open_regular(path: &Path, inode: u64) -> Result<std::fs::File> {
    let mut options = std::fs::File::options();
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
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && !metadata.permissions().readonly(),
        "Expected a writable regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(
            metadata.ino() == inode && metadata.nlink() == 1 && metadata.mode() & 0o7000 == 0,
            "Changed, linked or special workspace edit file"
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns the live handle and information is valid writable storage.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } != 0
                && information.nNumberOfLinks == 1
                && information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && (u64::from(information.nFileIndexHigh) << 32
                    | u64::from(information.nFileIndexLow))
                    == inode,
            "Changed, linked or special workspace edit file"
        );
    }
    Ok(file)
}

async fn read(fs: &dyn Fs, path: &Path, expected: Option<&Entry>) -> Result<Entry> {
    let Some(meta) = metadata(fs, path).await? else {
        return Ok(Entry::Missing);
    };
    ensure!(
        meta.is_writable,
        "Read-only workspace edit path: {}",
        path.display()
    );
    if meta.is_dir {
        return Ok(Entry::Directory(meta.inode));
    }
    if let Some(expected) = expected {
        // A newly occupied name may now refer to a file outside the original
        // edit. Reject the changed identity before opening it.
        ensure!(
            matches!(expected, Entry::File { inode, mtime, length, .. }
            if *inode == meta.inode && *mtime == meta.mtime && *length == meta.len),
            "Workspace edit file changed: {}",
            path.display()
        );
    }
    let (digest, permissions) = if fs.is_fake() {
        let bytes = fs.load_bytes(path).await?;
        ensure!(
            bytes.len() as u64 == meta.len,
            "Workspace edit file changed"
        );
        (Sha256::digest(&bytes).into(), None)
    } else {
        let path = path.to_owned();
        smol::unblock(move || {
            let file = open_regular(&path, meta.inode)?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.len() == meta.len
                    && metadata.modified()? == meta.mtime.timestamp_for_user(),
                "Workspace edit file changed"
            );
            // A rename may include large binary files. Bound each read to
            // the observed length plus one byte to detect concurrent growth.
            let mut input = file.take(meta.len.saturating_add(1));
            let mut digest = Sha256::new();
            ensure!(
                std::io::copy(&mut input, &mut digest)? == meta.len,
                "Workspace edit file changed"
            );
            anyhow::Ok((digest.finalize().into(), Some(metadata.permissions())))
        })
        .await?
    };
    Ok(Entry::File {
        inode: meta.inode,
        mtime: meta.mtime,
        length: meta.len,
        digest,
        permissions,
    })
}
