use crate::refactoring::move_exclusive;
use anyhow::{Context as _, Result, bail, ensure};
use fs::{Fs, MTime};
use std::{
    fs::Permissions,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) const LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub inode: u64,
    pub mtime: MTime,
    pub permissions: Option<Permissions>,
}

#[cfg(windows)]
fn file_index(handle: &std::fs::File) -> Result<u64> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle is live and the output buffer remains valid for this call.
    ensure!(
        unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } != 0
            && info.nNumberOfLinks == 1
            && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Unsupported linked source"
    );
    Ok((u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
}

pub(crate) async fn read(
    fs: &dyn Fs,
    root: &Path,
    path: &Path,
) -> Result<Option<(String, Identity)>> {
    let relative = path.strip_prefix(root)?;
    let parent = path.parent().context("Missing parent directory")?;
    let mut directory = root.to_owned();
    for component in relative.parent().context("Invalid file path")?.components() {
        ensure!(
            matches!(component, std::path::Component::Normal(_)),
            "Invalid directory"
        );
        directory.push(component);
        let meta = fs
            .metadata(&directory)
            .await?
            .context("Missing destination directory")?;
        ensure!(
            meta.is_dir && !meta.is_symlink,
            "Linked or invalid source directory"
        );
    }
    ensure!(
        fs.canonicalize(parent).await?
            == fs
                .canonicalize(root)
                .await?
                .join(relative.parent().context("Invalid file")?),
        "Directory changed during refactoring"
    );
    let Some(metadata) = fs.metadata(path).await? else {
        // metadata may follow a dangling symlink.
        ensure!(
            !fs.is_symlink(path).await.unwrap_or(false),
            "Linked refactoring target"
        );
        return Ok(None);
    };
    ensure!(
        !metadata.is_dir
            && !metadata.is_fifo
            && !metadata.is_symlink
            && metadata.is_writable
            && metadata.len <= LIMIT,
        "Refactoring needs a writable regular file under 8 MiB"
    );
    let permissions = if fs.is_fake() {
        None
    } else {
        let path = path.to_owned();
        Some(
            smol::unblock(move || -> Result<Permissions> {
                let info = path.symlink_metadata()?;
                ensure!(
                    info.is_file() && !info.permissions().readonly(),
                    "Invalid source permissions"
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    ensure!(
                        info.nlink() == 1
                            && info.ino() == metadata.inode
                            && info.mode() & 0o7000 == 0,
                        "Unsupported linked or special file"
                    );
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                    let handle = std::fs::File::options()
                        .read(true)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(path)?;
                    ensure!(
                        file_index(&handle)? == metadata.inode,
                        "The source file was replaced"
                    );
                }
                Ok(info.permissions())
            })
            .await?,
        )
    };
    let bytes = fs.load_bytes(path).await?;
    ensure!(
        bytes.len() as u64 == metadata.len
            && bytes.len() as u64 <= LIMIT
            && !bytes.contains(&0)
            && !bytes.starts_with(&[0xef, 0xbb, 0xbf]),
        "Changed, binary or BOM-encoded refactoring target"
    );
    let text = String::from_utf8(bytes).context("Expected UTF-8 source")?;
    Ok(Some((
        text,
        Identity {
            inode: metadata.inode,
            mtime: metadata.mtime,
            permissions,
        },
    )))
}

pub(crate) async fn check(
    fs: &dyn Fs,
    root: &Path,
    path: &Path,
    expected: Option<(&str, &Identity)>,
) -> Result<()> {
    match (expected, read(fs, root, path).await?) {
        (None, None) => Ok(()),
        (Some((text, identity)), Some((current, actual)))
            if current == text && *identity == actual =>
        {
            Ok(())
        }
        _ => bail!(
            "File changed or destination occupied: {}",
            path.strip_prefix(root)?.display()
        ),
    }
}

pub(crate) struct FileEdit<'a> {
    pub old_path: Option<&'a Path>,
    pub new_path: Option<&'a Path>,
    pub before: &'a str,
    pub after: &'a str,
}

pub(crate) trait DiskChange {
    fn file_edit(&self) -> FileEdit<'_>;
}

struct Step {
    index: usize,
    backup: Option<PathBuf>,
    published: Option<Identity>,
}

pub(crate) struct Journal {
    fs: Arc<dyn Fs>,
    root: Arc<Path>,
    steps: Vec<Step>,
}

impl Journal {
    pub fn new(fs: Arc<dyn Fs>, root: Arc<Path>) -> Self {
        Self {
            fs,
            root,
            steps: Vec::new(),
        }
    }

    pub async fn write(
        &mut self,
        index: usize,
        change: &impl DiskChange,
        original: Option<&Identity>,
        permissions: Option<Permissions>,
    ) -> Result<Option<Identity>> {
        let change = change.file_edit();
        let fs = self.fs.as_ref();
        let mut backup = None;
        if let Some(source) = change.old_path {
            let identity = original.context("Missing source identity")?;
            check(fs, &self.root, source, Some((change.before, identity))).await?;
            let path =
                source.with_file_name(format!(".luma-refactor-{:032x}", rand::random::<u128>()));
            move_exclusive(fs, source, &path).await?;
            backup = Some(path);
        }
        // Record each successful mutation before the next fallible filesystem
        // operation, including worktree refresh and verification of the moved inode.
        self.steps.push(Step {
            index,
            backup,
            published: None,
        });
        let step = self
            .steps
            .last_mut()
            .context("Missing refactoring journal")?;
        if let Some(backup) = step.backup.as_deref() {
            check(
                fs,
                &self.root,
                backup,
                Some((change.before, original.context("Missing source identity")?)),
            )
            .await?;
        }
        let Some(target) = change.new_path else {
            return Ok(None);
        };
        check(fs, &self.root, target, None).await?;
        if fs.is_fake() {
            fs.create_file(target, Default::default()).await?;
            let Some((_, identity)) = read(fs, &self.root, target).await? else {
                bail!("Failed to create refactoring target")
            };
            step.published = Some(identity);
            fs.write(target, change.after.as_bytes()).await?;
        } else {
            let target = target.to_owned();
            let after = change.after.to_owned();
            let identity = smol::unblock(move || -> Result<Identity> {
                let mut staged = tempfile::Builder::new()
                    .prefix(".luma-edit-")
                    .tempfile_in(target.parent().context("Missing destination directory")?)?;
                staged.write_all(after.as_bytes())?;
                if let Some(permissions) = permissions {
                    staged.as_file().set_permissions(permissions)?;
                }
                staged.as_file().sync_all()?;
                let metadata = staged.as_file().metadata()?;
                #[cfg(unix)]
                let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
                #[cfg(windows)]
                let inode = file_index(staged.as_file())?;
                #[cfg(not(any(unix, windows)))]
                let inode =
                    anyhow::bail!("File replacement requires persistent filesystem identities");
                let modified = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?;
                let identity = Identity {
                    inode,
                    mtime: MTime::from_seconds_and_nanos(
                        modified.as_secs(),
                        modified.subsec_nanos(),
                    ),
                    permissions: Some(metadata.permissions()),
                };
                staged
                    .persist_noclobber(target)
                    .map_err(|failure| failure.error)?;
                Ok(identity)
            })
            .await?;
            step.published = Some(identity);
        }
        let (actual, identity) = read(fs, &self.root, target)
            .await?
            .context("New refactoring target disappeared")?;
        ensure!(
            actual == change.after,
            "Refactoring target changed during publication"
        );
        if !fs.is_fake()
            && let Some(published) = &step.published
        {
            ensure!(
                published.inode == identity.inode,
                "Refactoring target was replaced"
            );
        }
        step.published = Some(identity.clone());
        Ok(Some(identity))
    }

    pub async fn finish(
        &self,
        changes: &[impl DiskChange],
        before: &[Option<Identity>],
    ) -> Result<()> {
        for step in &self.steps {
            if let Some(path) = &step.backup {
                let change = changes
                    .get(step.index)
                    .context("Missing change")?
                    .file_edit();
                check(
                    self.fs.as_ref(),
                    &self.root,
                    path,
                    Some((
                        change.before,
                        before
                            .get(step.index)
                            .and_then(Option::as_ref)
                            .context("Missing backup")?,
                    )),
                )
                .await?;
                self.fs.remove_file(path, Default::default()).await?;
            }
        }
        Ok(())
    }

    async fn retire(&self, target: &Path, text: &str, identity: &Identity) -> Result<PathBuf> {
        let fs = self.fs.as_ref();
        check(fs, &self.root, target, Some((text, identity))).await?;
        // Another editor can atomically replace the public path after check().
        // Only remove an isolated copy whose identity was verified after the move.
        let held = target.with_file_name(format!(".luma-rollback-{:032x}", rand::random::<u128>()));
        move_exclusive(fs, target, &held).await?;
        if let Err(error) = check(fs, &self.root, &held, Some((text, identity))).await {
            move_exclusive(fs, &held, target).await.with_context(|| {
                format!("The concurrent save was retained at {}", held.display())
            })?;
            return Err(error);
        }
        Ok(held)
    }

    async fn restore_original(
        &self,
        step: &Step,
        change: &FileEdit<'_>,
        original: Option<&Identity>,
    ) -> Result<()> {
        if let (Some(path), Some(source)) = (&step.backup, change.old_path) {
            let original = original.context("Missing backup")?;
            check(
                self.fs.as_ref(),
                &self.root,
                path,
                Some((change.before, original)),
            )
            .await?;
            check(self.fs.as_ref(), &self.root, source, None).await?;
            move_exclusive(self.fs.as_ref(), path, source).await?;
        }
        Ok(())
    }

    async fn recover(
        &self,
        step: &Step,
        change: &FileEdit<'_>,
        original: Option<&Identity>,
    ) -> Result<()> {
        if let Some(path) = &step.backup {
            check(
                self.fs.as_ref(),
                &self.root,
                path,
                Some((change.before, original.context("Missing backup")?)),
            )
            .await?;
        }
        let (Some(target), Some(published)) = (change.new_path, &step.published) else {
            return self.restore_original(step, change, original).await;
        };
        let held = match self.retire(target, change.after, published).await {
            Ok(held) => held,
            Err(error) => {
                if change.old_path != change.new_path {
                    self.restore_original(step, change, original)
                        .await
                        .with_context(|| format!("Failed to restore the source after {error:#}"))?;
                }
                return Err(error);
            }
        };
        let restore = async {
            self.restore_original(step, change, original).await?;
            check(
                self.fs.as_ref(),
                &self.root,
                &held,
                Some((change.after, published)),
            )
            .await?;
            self.fs.remove_file(&held, Default::default()).await
        }
        .await;
        restore.with_context(|| format!("Retained recovery file at {}", held.display()))
    }

    pub async fn rollback(
        &self,
        changes: &[impl DiskChange],
        before: &[Option<Identity>],
    ) -> Result<()> {
        let mut errors = Vec::new();
        for step in self.steps.iter().rev() {
            let change = changes
                .get(step.index)
                .context("Missing inverse edit")?
                .file_edit();
            let original = before.get(step.index).and_then(Option::as_ref);
            if let Err(error) = self.recover(step, &change, original).await {
                errors.push(format!("{error:#} (backup {:?})", step.backup));
            }
        }
        ensure!(
            errors.is_empty(),
            "Recovery requires attention: {}",
            errors.join(", ")
        );
        Ok(())
    }
}
