use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use crate::policy::EDIT_STAGING_PREFIX;

#[cfg(unix)]
mod local;
#[cfg(windows)]
#[path = "endpoint/windows.rs"]
mod local;
mod sftp;

#[cfg(test)]
mod tests;

const BLOCK_SIZE: usize = 32 * 1024;
const CONFLICT: &str = "The file changed. Compare or reload it before saving.";
const UNSAFE_PATH: &str = "Unsafe path, symbolic link or special file.";
const UNSUPPORTED_REPLACE: &str = "Safe replacement is unavailable. Save as a new file.";
const UNKNOWN_RESULT: &str = "Save result unknown. Check the destination before retrying.";
const CHECK_PERMISSIONS: &str = "The file was saved. Verify its permissions before continuing.";
const EXISTS: &str = "The destination already exists.";

#[derive(Debug)]
pub struct UnconfirmedDraft(pub PathBuf);

impl std::fmt::Display for UnconfirmedDraft {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("A temporary file may remain. Check it before retrying.")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(with = "path_serde")]
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<i64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

pub(crate) mod path_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::path::{Path, PathBuf};

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => serializer.serialize_str(text),
            #[cfg(unix)]
            None => {
                use std::os::unix::ffi::OsStrExt;
                serializer.serialize_bytes(path.as_os_str().as_bytes())
            }
            #[cfg(not(unix))]
            None => Err(serde::ser::Error::custom("Unsupported file name.")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Encoded {
            Text(String),
            #[cfg(unix)]
            Bytes(Vec<u8>),
        }

        match Encoded::deserialize(deserializer)? {
            Encoded::Text(text) => Ok(PathBuf::from(text)),
            #[cfg(unix)]
            Encoded::Bytes(bytes) => {
                use std::{ffi::OsString, os::unix::ffi::OsStringExt};
                Ok(PathBuf::from(OsString::from_vec(bytes)))
            }
        }
    }
}

#[derive(Clone)]
pub struct Endpoint {
    remote: Option<Arc<sftp::Remote>>,
    home: PathBuf,
    id: String,
    label: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Create,
    Resume,
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| anyhow!("Local file operation interrupted."))?
        .map_err(|error| {
            anyhow!(match error.kind() {
                io::ErrorKind::PermissionDenied => "Permission denied.",
                io::ErrorKind::NotFound => "File or folder not found.",
                io::ErrorKind::AlreadyExists => "A file or folder already exists.",
                io::ErrorKind::DirectoryNotEmpty => "The folder is not empty.",
                io::ErrorKind::ReadOnlyFilesystem => "The file system is read-only.",
                io::ErrorKind::StorageFull => "Not enough disk space.",
                io::ErrorKind::Unsupported => "File operation unsupported.",
                io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory => UNSAFE_PATH,
                _ => "Local file operation failed.",
            })
        })
}

async fn local_path<T: Send + 'static>(
    path: &Path,
    operation: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
) -> Result<T> {
    let path = path.to_owned();
    blocking(move || operation(&path)).await
}

impl Endpoint {
    pub fn local() -> Self {
        Self {
            remote: None,
            home: dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            id: "local".into(),
            label: "Local".into(),
        }
    }

    pub async fn connect(command: Command, id: String, label: String) -> Result<Self> {
        ensure!(!id.is_empty() && id != "local", "Invalid server identity.");
        let (remote, home) = sftp::Remote::connect(command).await?;
        Ok(Self {
            remote: Some(remote),
            home,
            id,
            label,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn is_local(&self) -> bool {
        self.remote.is_none()
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn active(&self) -> bool {
        self.remote.as_ref().is_none_or(|remote| remote.active())
    }

    pub fn close(&self) {
        if let Some(remote) = &self.remote {
            remote.close();
        }
    }

    pub async fn list(&self, path: &Path) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.list_batches(path, |batch| {
            entries.extend(batch);
            true
        })
        .await?;
        Ok(entries)
    }

    pub async fn list_batches(
        &self,
        path: &Path,
        mut batch: impl FnMut(Vec<Entry>) -> bool + Send,
    ) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.list_batches(path, batch).await;
        }
        let mut directory = local_path(path, local::Directory::open).await?;
        loop {
            let (next, entries) = blocking(move || {
                let entries = directory.read_batch()?;
                Ok((directory, entries))
            })
            .await?;
            if entries.is_empty() || !batch(entries) {
                return Ok(());
            }
            directory = next;
        }
    }

    pub async fn stat(&self, path: &Path) -> Result<Option<Entry>> {
        if let Some(remote) = &self.remote {
            return remote.stat(path).await;
        }
        local_path(path, |path| match local::stat(path) {
            Ok(entry) => Ok(Some(entry)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .await
    }

    pub async fn canonical(&self, path: &Path) -> Result<PathBuf> {
        if let Some(remote) = &self.remote {
            return remote.canonical(path).await;
        }
        local_path(path, |path| path.canonicalize()).await
    }

    pub async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        if let Some(remote) = &self.remote {
            return remote.read_link(path).await;
        }
        local_path(path, local::read_link).await
    }

    pub async fn mkdir(&self, path: &Path) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.mkdir(path).await;
        }
        local_path(path, local::mkdir).await
    }

    pub async fn rename(&self, from: &Path, to: &Path, replace: bool) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.rename(from, to, replace).await;
        }
        let to = to.to_owned();
        local_path(from, move |from| local::rename(from, &to, replace)).await
    }

    pub async fn remove(&self, path: &Path, directory: bool) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.remove(path, directory).await;
        }
        local_path(path, move |path| local::remove(path, directory)).await
    }

    pub async fn chmod(&self, path: &Path, mode: u32) -> Result<()> {
        ensure!(mode <= 0o777, "Invalid file permissions.");
        if let Some(remote) = &self.remote {
            return remote.chmod(path, mode).await;
        }
        local_path(path, move |path| local::chmod(path, mode)).await
    }

    pub async fn available_space(&self, path: &Path) -> Result<Option<u64>> {
        if let Some(remote) = &self.remote {
            return remote.available_space(path).await;
        }
        local_path(path, local::available_space).await
    }

    pub async fn open_read(&self, path: &Path) -> Result<FileHandle> {
        self.open(path, Access::Read).await
    }

    pub async fn open_write(&self, path: &Path, resume: bool) -> Result<FileHandle> {
        self.open(
            path,
            if resume {
                Access::Resume
            } else {
                Access::Create
            },
        )
        .await
    }

    async fn open(&self, path: &Path, access: Access) -> Result<FileHandle> {
        let file = if let Some(remote) = &self.remote {
            OpenFile::Remote(remote.open(path, access).await?)
        } else {
            OpenFile::Local(Arc::new(
                local_path(path, move |path| local::open(path, access)).await?,
            ))
        };
        Ok(FileHandle(file))
    }
}

pub struct FileHandle(OpenFile);

enum OpenFile {
    Local(Arc<File>),
    Remote(sftp::Handle),
}

impl FileHandle {
    pub(crate) async fn chmod(&self, mode: u32) -> Result<()> {
        ensure!(mode <= 0o777, "Invalid file permissions.");
        match &self.0 {
            OpenFile::Remote(handle) => handle.chmod(mode).await,
            #[cfg(unix)]
            OpenFile::Local(file) => {
                use std::os::unix::fs::PermissionsExt;
                let file = file.clone();
                blocking(move || file.set_permissions(std::fs::Permissions::from_mode(mode))).await
            }
            #[cfg(windows)]
            OpenFile::Local(_) => Err(anyhow!("File operation unsupported.")),
        }
    }

    pub(crate) async fn identity(&self) -> Result<Option<(u64, u64)>> {
        #[cfg(unix)]
        if let OpenFile::Local(file) = &self.0 {
            use std::os::unix::fs::MetadataExt;
            let file = file.clone();
            return blocking(move || {
                let metadata = file.metadata()?;
                Ok(Some((metadata.dev(), metadata.ino())))
            })
            .await;
        }
        Ok(None)
    }

    pub async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let len = len.min(BLOCK_SIZE);
        if len == 0 {
            return Ok(Vec::new());
        }
        match &self.0 {
            OpenFile::Remote(handle) => handle.read_at(offset, len).await,
            OpenFile::Local(file) => {
                let file = file.clone();
                blocking(move || {
                    let mut bytes = vec![0; len];
                    let read = local::read_at(&file, &mut bytes, offset)?;
                    bytes.truncate(read);
                    Ok(bytes)
                })
                .await
            }
        }
    }

    pub async fn write_at(&self, mut offset: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            offset.checked_add(bytes.len() as u64).is_some(),
            "Invalid file offset."
        );
        match &self.0 {
            OpenFile::Remote(handle) => handle.write_at(offset, bytes).await,
            OpenFile::Local(file) => {
                for chunk in bytes.chunks(BLOCK_SIZE * 8) {
                    let file = file.clone();
                    let data = chunk.to_owned();
                    blocking(move || local::write_all_at(&file, &data, offset)).await?;
                    offset += chunk.len() as u64;
                }
                Ok(())
            }
        }
    }

    pub async fn sync(&self) -> Result<()> {
        match &self.0 {
            OpenFile::Remote(handle) => handle.sync().await,
            OpenFile::Local(file) => {
                let file = file.clone();
                blocking(move || file.sync_all()).await
            }
        }
    }

    pub async fn close(self) -> Result<()> {
        match self.0 {
            OpenFile::Remote(handle) => handle.close().await,
            OpenFile::Local(file) => {
                blocking(move || {
                    let file = Arc::try_unwrap(file).map_err(|_| io::ErrorKind::WouldBlock)?;
                    local::close(file)
                })
                .await
            }
        }
    }
}

pub async fn read_range(
    endpoint: &Endpoint,
    path: &Path,
    offset: u64,
    limit: usize,
) -> Result<Vec<u8>> {
    let file = endpoint.open_read(path).await?;
    let mut bytes = Vec::with_capacity(limit.min(BLOCK_SIZE));
    while bytes.len() < limit {
        let next = offset
            .checked_add(bytes.len() as u64)
            .context("Invalid file offset.")?;
        let block = file.read_at(next, limit - bytes.len()).await?;
        if block.is_empty() {
            break;
        }
        bytes.extend_from_slice(&block);
    }
    file.close().await?;
    Ok(bytes)
}

async fn check_version(endpoint: &Endpoint, expected: &Entry, contents: &[u8]) -> Result<()> {
    ensure!(
        expected.kind == Kind::File
            && expected.size == contents.len() as u64
            && endpoint.stat(&expected.path).await?.as_ref() == Some(expected),
        CONFLICT
    );
    let file = endpoint.open_read(&expected.path).await?;
    let mut offset = 0;
    while offset < contents.len() {
        let block = file.read_at(offset as u64, contents.len() - offset).await?;
        ensure!(
            !block.is_empty() && contents[offset..].starts_with(&block),
            CONFLICT
        );
        offset += block.len();
    }
    ensure!(file.read_at(offset as u64, 1).await?.is_empty(), CONFLICT);
    file.close().await?;
    ensure!(
        endpoint.stat(&expected.path).await?.as_ref() == Some(expected),
        CONFLICT
    );
    Ok(())
}

pub async fn replace_text(
    endpoint: &Endpoint,
    expected: &Entry,
    original: &[u8],
    new: &[u8],
) -> Result<Entry> {
    ensure!(
        expected.mode.is_none_or(|mode| mode <= 0o777),
        UNSUPPORTED_REPLACE
    );
    ensure!(
        endpoint
            .remote
            .as_ref()
            .is_none_or(|remote| remote.can_replace()),
        UNSUPPORTED_REPLACE
    );
    check_version(endpoint, expected, original).await?;
    save_text(endpoint, &expected.path, Some((expected, original)), new).await
}

pub async fn write_new_text(endpoint: &Endpoint, path: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(endpoint.stat(path).await?.is_none(), EXISTS);
    save_text(endpoint, path, None, bytes).await?;
    Ok(())
}

#[cfg(unix)]
async fn check_local_draft(writer: &FileHandle, path: &Path, remove: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let OpenFile::Local(file) = &writer.0 else {
        return Err(anyhow!(UNSAFE_PATH));
    };
    let file = file.clone();
    // Keep the exclusive handle alive through the check so its inode cannot be reused.
    local_path(path, move |path| {
        let original = file.metadata()?;
        let current = local::open(path, Access::Read)?.metadata()?;
        if original.dev() != current.dev()
            || original.ino() != current.ino()
            || current.nlink() != 1
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if remove {
            local::remove(path, false)?;
        }
        Ok(())
    })
    .await
}

async fn save_text(
    endpoint: &Endpoint,
    path: &Path,
    previous: Option<(&Entry, &[u8])>,
    bytes: &[u8],
) -> Result<Entry> {
    let temporary = path.with_file_name(format!("{EDIT_STAGING_PREFIX}{}.tmp", Uuid::new_v4()));
    let file = match endpoint.open_write(&temporary, false).await {
        Ok(file) => file,
        Err(error) => {
            // SFTP can fail after OPEN but before the handle has been validated.
            if matches!(endpoint.stat(&temporary).await, Ok(None)) {
                return Err(error);
            }
            return Err(error.context(UnconfirmedDraft(temporary)));
        }
    };
    let mut writer = Some(file);
    let mode = previous.and_then(|(entry, _)| entry.mode);
    let publish = async {
        let file = writer.as_ref().context(UNSAFE_PATH)?;
        let empty = endpoint.stat(&temporary).await?.context(UNSAFE_PATH)?;
        ensure!(
            empty.kind == Kind::File
                && empty.size == 0
                && (empty.mode == Some(0o600) || cfg!(windows) && endpoint.is_local()),
            "Could not verify private draft permissions."
        );
        if let Some((expected, _)) = previous {
            ensure!(
                empty.uid == expected.uid && empty.gid == expected.gid,
                UNSUPPORTED_REPLACE
            );
            if !endpoint.is_local() && mode != empty.mode {
                // Check FSETSTAT support without making unpublished bytes readable.
                file.chmod(0o600).await.context(UNSUPPORTED_REPLACE)?;
            }
        }
        file.write_at(0, bytes).await?;
        file.sync().await?;
        // Windows denies rename while the writer is open. On SFTP, consume
        // CLOSE errors before committing unless FSETSTAT still needs this handle.
        if (cfg!(windows) && endpoint.is_local())
            || (!endpoint.is_local() && mode.is_none_or(|mode| Some(mode) == empty.mode))
        {
            writer.take().context(UNSAFE_PATH)?.close().await?;
        }
        let staged = endpoint.stat(&temporary).await?.context(CONFLICT)?;
        ensure!(
            staged.mode == empty.mode && staged.uid == empty.uid && staged.gid == empty.gid,
            CONFLICT
        );
        check_version(endpoint, &staged, bytes).await?;
        if let Some((expected, original)) = previous {
            check_version(endpoint, expected, original).await?;
        } else {
            ensure!(endpoint.stat(path).await?.is_none(), EXISTS);
        }
        ensure!(
            endpoint.stat(&temporary).await?.as_ref() == Some(&staged),
            CONFLICT
        );
        #[cfg(unix)]
        if endpoint.is_local() {
            check_local_draft(writer.as_ref().context(UNSAFE_PATH)?, &temporary, false).await?;
        }
        endpoint
            .rename(&temporary, path, previous.is_some())
            .await
            .map_err(|error| {
                if endpoint.active() {
                    error
                } else {
                    error.context(UNKNOWN_RESULT)
                }
            })?;
        Ok::<_, anyhow::Error>(Entry {
            path: path.to_owned(),
            ..staged
        })
    }
    .await;
    let mut saved = match publish {
        Ok(saved) => saved,
        Err(error) => {
            #[cfg(unix)]
            if endpoint.is_local()
                && let Some(file) = &writer
                && check_local_draft(file, &temporary, true).await.is_ok()
            {
                return Err(error);
            }
            return Err(error.context(UnconfirmedDraft(temporary)));
        }
    };

    // A successful rename alone does not prove the published bytes are still ours.
    check_version(endpoint, &saved, bytes)
        .await
        .context(UNKNOWN_RESULT)?;
    if let Some(file) = writer {
        if let Some(mode) = mode.filter(|mode| Some(*mode) != saved.mode) {
            #[cfg(unix)]
            if endpoint.is_local() {
                check_local_draft(&file, path, false)
                    .await
                    .context(UNKNOWN_RESULT)?;
            }
            file.chmod(mode).await.context(CHECK_PERMISSIONS)?;
            saved.mode = Some(mode);
            ensure!(
                endpoint
                    .stat(path)
                    .await
                    .context(CHECK_PERMISSIONS)?
                    .as_ref()
                    == Some(&saved),
                CHECK_PERMISSIONS
            );
        }
        file.close().await.context(UNKNOWN_RESULT)?;
    }
    Ok(saved)
}
