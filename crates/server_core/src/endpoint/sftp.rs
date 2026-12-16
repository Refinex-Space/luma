use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use russh_sftp::{
    client::{RawSftpSession, error::Error, rawsession::SftpResult},
    extensions,
    protocol::{FileAttributes, Name, OpenFlags, SftpHandle, SftpString, StatusCode},
};
use tokio::{
    io::{self, AsyncReadExt},
    process::{ChildStderr, Command},
    sync::watch,
};
use zeroize::Zeroizing;

use super::{
    Access, BLOCK_SIZE, Endpoint, Entry, FileHandle, Kind, OpenFile, UNSAFE_PATH,
    UNSUPPORTED_REPLACE,
};

const DISCONNECTED: &str = "SFTP disconnected.";
const INVALID_RESPONSE: &str = "Invalid SFTP response.";
const CONNECTION_ERROR: &str = "Could not start the SFTP subsystem.";

pub(super) struct Remote {
    session: RawSftpSession,
    shutdown: watch::Sender<bool>,
    runtime: tokio::runtime::Handle,
    posix_rename: bool,
    fsync: bool,
    statvfs: bool,
    read_size: usize,
    write_size: usize,
}

impl Endpoint {
    pub(crate) async fn transfer_mkdir(
        &self,
        path: &Path,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.mkdir_checked(path, check).await;
        }
        check()?;
        self.mkdir(path).await
    }

    pub(crate) async fn transfer_rename(
        &self,
        from: &Path,
        to: &Path,
        replace: bool,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.rename_checked(from, to, replace, check).await;
        }
        check()?;
        self.rename(from, to, replace).await
    }

    pub(crate) async fn create_staging(
        &self,
        path: &Path,
        check: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<FileHandle> {
        if let Some(remote) = &self.remote {
            let handle = remote.open_checked(path, Access::Create, check).await?;
            return Ok(FileHandle(OpenFile::Remote(handle)));
        }
        check()?;
        self.open_write(path, false).await
    }
}

impl FileHandle {
    pub(crate) fn is_local(&self) -> bool {
        matches!(self.0, OpenFile::Local(_))
    }

    pub(crate) fn write_size(&self) -> usize {
        match &self.0 {
            OpenFile::Remote(handle) => handle.remote.write_size,
            OpenFile::Local(_) => BLOCK_SIZE,
        }
    }
}

async fn drain_stderr(mut stderr: ChildStderr) -> &'static str {
    let mut buffer = Zeroizing::new([0u8; 4096]);
    let mut reason = CONNECTION_ERROR;
    while let Ok(count) = stderr.read(&mut *buffer).await {
        if count == 0 {
            break;
        }
        let bytes = &buffer[..count];
        let contains = |pattern: &[u8]| {
            bytes
                .windows(pattern.len())
                .any(|part| part.eq_ignore_ascii_case(pattern))
        };
        if contains(b"REMOTE HOST IDENTIFICATION HAS CHANGED")
            || contains(b"Host key verification failed")
        {
            reason = "SSH host key verification failed.";
        } else if reason == CONNECTION_ERROR {
            if contains(b"Permission denied") {
                reason = "SSH authentication failed.";
            } else if contains(b"Connection refused") {
                reason = "SSH connection refused.";
            } else if contains(b"Could not resolve hostname") {
                reason = "Could not resolve SSH host.";
            } else if contains(b"timed out") {
                reason = "SSH connection timed out.";
            }
        }
    }
    reason
}

impl Remote {
    pub(super) async fn connect(mut command: Command) -> Result<(Arc<Self>, PathBuf)> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| anyhow!(CONNECTION_ERROR))?;
        let stdin = child.stdin.take().context(CONNECTION_ERROR)?;
        let stdout = child.stdout.take().context(CONNECTION_ERROR)?;
        let stderr = child.stderr.take().context(CONNECTION_ERROR)?;
        let (shutdown, mut stop) = watch::channel(false);
        let stderr = tokio::spawn(drain_stderr(stderr));
        tokio::spawn(async move {
            let outcome = tokio::select! {
                result = child.wait() => result.map(|_| ()),
                _ = stop.changed() => child.kill().await,
            };
            if outcome.is_err() {
                log::debug!("SFTP process exited during shutdown");
            }
        });

        let mut session = RawSftpSession::new(io::join(stdout, stdin));
        // The first exchange includes interactive host-key and MFA prompts.
        session.set_timeout(180);
        let version = match session.init().await {
            Ok(version) => version,
            Err(_) => {
                shutdown.send_replace(true);
                let reason = tokio::time::timeout(Duration::from_millis(250), stderr)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(CONNECTION_ERROR);
                bail!(reason);
            }
        };
        session.set_timeout(30);
        ensure!(version.version == 3, "Unsupported SFTP version.");
        let supported = |name, value| {
            version
                .extensions
                .get(name)
                .is_some_and(|actual| actual == value)
        };
        let mut read_size = BLOCK_SIZE;
        let mut write_size = BLOCK_SIZE;
        if supported(extensions::LIMITS, "1") {
            let limits = session
                .limits()
                .await
                .map_err(|_| anyhow!(INVALID_RESPONSE))?;
            if limits.max_read_len > 0 {
                read_size = limits.max_read_len.min(BLOCK_SIZE as u64) as usize;
            }
            if limits.max_write_len > 0 {
                write_size = limits.max_write_len.min(BLOCK_SIZE as u64) as usize;
            }
            session.set_limits(limits.into());
        }
        let remote = Arc::new(Self {
            session,
            shutdown,
            runtime: tokio::runtime::Handle::current(),
            posix_rename: supported(extensions::POSIX_RENAME, "1"),
            fsync: supported(extensions::FSYNC, "1"),
            statvfs: supported(extensions::STATVFS, "2"),
            read_size,
            write_size,
        });
        let home = single_path(remote.request(remote.session.realpath(".")).await?)?;
        wire_path(&home)?;
        Ok((remote, home))
    }

    pub(super) fn active(&self) -> bool {
        !*self.shutdown.borrow() && !self.shutdown.is_closed()
    }

    pub(super) fn close(&self) {
        self.shutdown.send_replace(true);
    }

    pub(super) fn can_replace(&self) -> bool {
        self.posix_rename
    }

    async fn request<T>(&self, request: impl Future<Output = SftpResult<T>>) -> Result<T> {
        ensure!(self.active(), DISCONNECTED);
        request.await.map_err(|error| self.error(error))
    }

    fn error(&self, error: Error) -> anyhow::Error {
        let message = match error {
            Error::Status(status) => match status.status_code {
                StatusCode::NoSuchFile => "File or folder not found.",
                StatusCode::PermissionDenied => "Permission denied.",
                StatusCode::OpUnsupported => "File operation unsupported.",
                StatusCode::Failure => "The server rejected the file operation.",
                _ => {
                    self.close();
                    INVALID_RESPONSE
                }
            },
            Error::Limited(_) => "SFTP server limit reached.",
            Error::Timeout => {
                self.close();
                "SFTP request timed out."
            }
            _ => {
                self.close();
                DISCONNECTED
            }
        };
        anyhow!(message)
    }

    async fn lstat(&self, path: &Path) -> Result<Option<Entry>> {
        ensure!(self.active(), DISCONNECTED);
        match self.session.lstat(wire_path(path)?).await {
            Ok(result) => Ok(Some(entry(path.to_owned(), result.attrs))),
            Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
            Err(error) => Err(self.error(error)),
        }
    }

    // SFTP v3 has no directory-relative open or O_NOFOLLOW. Walk parents in
    // order and check the opened handle again before transferring any bytes.
    async fn parents_exist(&self, path: &Path) -> Result<bool> {
        wire_path(path)?;
        let ancestors: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|path| path.parent().is_some())
            .collect();
        for ancestor in ancestors.into_iter().rev() {
            match self.lstat(ancestor).await? {
                Some(entry) => ensure!(entry.kind == Kind::Directory, UNSAFE_PATH),
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    async fn target(&self, path: &Path) -> Result<SftpString> {
        ensure!(path.file_name().is_some(), UNSAFE_PATH);
        ensure!(self.parents_exist(path).await?, "File or folder not found.");
        wire_path(path)
    }

    pub(super) async fn stat(&self, path: &Path) -> Result<Option<Entry>> {
        if !self.parents_exist(path).await? {
            return Ok(None);
        }
        self.lstat(path).await
    }

    pub(super) async fn canonical(&self, path: &Path) -> Result<PathBuf> {
        let result = single_path(
            self.request(self.session.realpath(wire_path(path)?))
                .await?,
        )?;
        wire_path(&result)?;
        Ok(result)
    }

    pub(super) async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        let path = self.target(path).await?;
        single_path(self.request(self.session.readlink(path)).await?)
    }

    pub(super) async fn mkdir(&self, path: &Path) -> Result<()> {
        self.mkdir_checked(path, || Ok(())).await
    }

    async fn mkdir_checked(&self, path: &Path, check: impl FnOnce() -> Result<()>) -> Result<()> {
        let path = self.target(path).await?;
        check()?;
        self.request(self.session.mkdir(path, permissions(0o700)))
            .await?;
        Ok(())
    }

    pub(super) async fn remove(&self, path: &Path, directory: bool) -> Result<()> {
        let path = self.target(path).await?;
        if directory {
            self.request(self.session.rmdir(path)).await?;
        } else {
            self.request(self.session.remove(path)).await?;
        }
        Ok(())
    }

    pub(super) async fn rename(&self, from: &Path, to: &Path, replace: bool) -> Result<()> {
        self.rename_checked(from, to, replace, || Ok(())).await
    }

    async fn rename_checked(
        &self,
        from: &Path,
        to: &Path,
        replace: bool,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let old = self.target(from).await?;
        let new = self.target(to).await?;
        if replace {
            ensure!(
                self.posix_rename && from.parent() == to.parent(),
                UNSUPPORTED_REPLACE
            );
            for path in [from, to] {
                ensure!(
                    self.lstat(path)
                        .await?
                        .is_some_and(|entry| entry.kind == Kind::File),
                    UNSAFE_PATH
                );
            }
            check()?;
            self.request(self.session.posix_rename(old, new)).await?;
        } else {
            ensure!(
                self.lstat(to).await?.is_none(),
                "A file or folder already exists."
            );
            check()?;
            self.request(self.session.rename(old, new)).await?;
        }
        Ok(())
    }

    pub(super) async fn chmod(&self, path: &Path, mode: u32) -> Result<()> {
        let target = self.target(path).await?;
        ensure!(
            self.lstat(path)
                .await?
                .is_some_and(|entry| matches!(entry.kind, Kind::File | Kind::Directory)),
            UNSAFE_PATH
        );
        self.request(self.session.setstat(target, permissions(mode)))
            .await?;
        Ok(())
    }

    pub(super) async fn available_space(&self, path: &Path) -> Result<Option<u64>> {
        ensure!(self.active(), DISCONNECTED);
        if !self.statvfs {
            return Ok(None);
        }
        ensure!(
            self.stat(path)
                .await?
                .is_some_and(|entry| matches!(entry.kind, Kind::File | Kind::Directory)),
            UNSAFE_PATH
        );
        let info = self.request(self.session.statvfs(wire_path(path)?)).await?;
        Ok(info.blocks_avail.checked_mul(info.fragment_size))
    }

    // Once OPEN has been sent, cancellation must still consume the reply to
    // close its handle. A dropped JoinHandle leaves this short task running.
    async fn acquire(
        self: &Arc<Self>,
        path: SftpString,
        access: Option<Access>,
        check: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<Handle> {
        let remote = self.clone();
        tokio::spawn(async move {
            check()?;
            let response = if let Some(access) = access {
                let (flags, attrs) = match access {
                    Access::Read => (OpenFlags::READ, FileAttributes::default()),
                    Access::Create => (
                        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                        permissions(0o600),
                    ),
                    Access::Resume => (OpenFlags::WRITE, FileAttributes::default()),
                };
                remote
                    .request(remote.session.open(path, flags, attrs))
                    .await?
            } else {
                remote.request(remote.session.opendir(path)).await?
            };
            Ok(Handle {
                remote,
                id: Some(response.handle),
            })
        })
        .await
        .map_err(|_| anyhow!(DISCONNECTED))?
    }

    pub(super) async fn list_batches(
        self: &Arc<Self>,
        path: &Path,
        mut batch: impl FnMut(Vec<Entry>) -> bool + Send,
    ) -> Result<()> {
        ensure!(
            self.stat(path)
                .await?
                .is_some_and(|entry| entry.kind == Kind::Directory),
            UNSAFE_PATH
        );
        let directory = self.acquire(wire_path(path)?, None, || Ok(())).await?;
        loop {
            let name = match self.session.readdir(directory.id()?).await {
                Ok(name) => name,
                Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
                Err(error) => return Err(self.error(error)),
            };
            ensure!(!name.files.is_empty(), INVALID_RESPONSE);
            let mut entries = Vec::new();
            for file in name.files {
                if matches!(file.filename.as_bytes(), b"." | b"..") {
                    continue;
                }
                let child = child_path(path, file.filename)?;
                entries.push(entry(child, file.attrs));
            }
            if !entries.is_empty() && !batch(entries) {
                break;
            }
        }
        directory.close().await
    }

    pub(super) async fn open(self: &Arc<Self>, path: &Path, access: Access) -> Result<Handle> {
        self.open_checked(path, access, || Ok(())).await
    }

    async fn open_checked(
        self: &Arc<Self>,
        path: &Path,
        access: Access,
        check: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<Handle> {
        let target = self.target(path).await?;
        let before = self.lstat(path).await?;
        if access == Access::Create {
            ensure!(before.is_none(), "A file or folder already exists.");
        } else {
            ensure!(
                before.as_ref().context("File or folder not found.")?.kind == Kind::File,
                UNSAFE_PATH
            );
        }
        let file = self.acquire(target, Some(access), check).await?;
        let attrs = self.request(self.session.fstat(file.id()?)).await?.attrs;
        let opened = entry(path.to_owned(), attrs);
        ensure!(
            opened.kind == Kind::File && before.is_none_or(|entry| entry == opened),
            UNSAFE_PATH
        );
        ensure!(
            self.lstat(path).await?.as_ref() == Some(&opened),
            UNSAFE_PATH
        );
        Ok(file)
    }
}

fn permissions(mode: u32) -> FileAttributes {
    FileAttributes {
        permissions: Some(mode),
        ..Default::default()
    }
}

fn entry(path: PathBuf, attrs: FileAttributes) -> Entry {
    let kind = if attrs.is_regular() {
        Kind::File
    } else if attrs.is_dir() {
        Kind::Directory
    } else if attrs.is_symlink() {
        Kind::Symlink
    } else {
        Kind::Other
    };
    Entry {
        path,
        kind,
        size: attrs.len(),
        modified: attrs.mtime.map(i64::from),
        mode: attrs.permissions.map(|mode| mode & 0o7777),
        uid: attrs.uid,
        gid: attrs.gid,
    }
}

fn wire_path(path: &Path) -> Result<SftpString> {
    let mut components = path.components();
    ensure!(
        matches!(components.next(), Some(Component::RootDir))
            && components.all(|part| matches!(part, Component::Normal(_))),
        UNSAFE_PATH
    );
    // A trailing slash or "/." makes even LSTAT follow a directory symlink.
    let path = path.components().collect::<PathBuf>();
    #[cfg(unix)]
    let path = SftpString::from(path);
    #[cfg(windows)]
    let path = SftpString::from(path.to_str().context(UNSAFE_PATH)?.replace('\\', "/"));
    ensure!(!path.contains(&0) && !path.starts_with(b"//"), UNSAFE_PATH);
    Ok(path)
}

fn raw_path(path: SftpString) -> Result<PathBuf> {
    ensure!(!path.contains(&0) && !path.is_empty(), UNSAFE_PATH);
    #[cfg(unix)]
    return Ok(PathBuf::from(&path));
    #[cfg(windows)]
    {
        let text = path.to_str().map_err(|_| anyhow!(UNSAFE_PATH))?;
        ensure!(!text.contains(['\\', ':']), UNSAFE_PATH);
        Ok(PathBuf::from(text))
    }
}

pub(super) fn child_path(parent: &Path, filename: SftpString) -> Result<PathBuf> {
    ensure!(
        !filename.contains(&b'/') && !matches!(filename.as_bytes(), b"." | b".."),
        UNSAFE_PATH
    );
    Ok(parent.join(raw_path(filename)?))
}

fn single_path(name: Name) -> Result<PathBuf> {
    ensure!(name.files.len() == 1, INVALID_RESPONSE);
    raw_path(
        name.files
            .into_iter()
            .next()
            .context(INVALID_RESPONSE)?
            .filename,
    )
}

pub(super) struct Handle {
    remote: Arc<Remote>,
    id: Option<SftpHandle>,
}

impl Handle {
    pub(super) async fn chmod(&self, mode: u32) -> Result<()> {
        self.remote
            .request(self.remote.session.fsetstat(self.id()?, permissions(mode)))
            .await?;
        Ok(())
    }

    fn id(&self) -> Result<&SftpHandle> {
        ensure!(self.remote.active(), DISCONNECTED);
        self.id.as_ref().context(DISCONNECTED)
    }

    pub(super) async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let len = len.min(self.remote.read_size);
        match self
            .remote
            .session
            .read(self.id()?, offset, len as u32)
            .await
        {
            Ok(reply) => {
                ensure!(
                    !reply.data.is_empty() && reply.data.len() <= len,
                    INVALID_RESPONSE
                );
                Ok(reply.data)
            }
            Err(Error::Status(status)) if status.status_code == StatusCode::Eof => Ok(Vec::new()),
            Err(error) => Err(self.remote.error(error)),
        }
    }

    pub(super) async fn write_at(&self, mut offset: u64, bytes: &[u8]) -> Result<()> {
        for block in bytes.chunks(self.remote.write_size) {
            self.remote
                .request(
                    self.remote
                        .session
                        .write(self.id()?, offset, block.to_owned()),
                )
                .await?;
            offset += block.len() as u64;
        }
        Ok(())
    }

    pub(super) async fn sync(&self) -> Result<()> {
        let id = self.id()?;
        if self.remote.fsync {
            self.remote.request(self.remote.session.fsync(id)).await?;
        }
        Ok(())
    }

    pub(super) async fn close(mut self) -> Result<()> {
        let id = self.id.take().context(DISCONNECTED)?;
        self.remote.request(self.remote.session.close(id)).await?;
        Ok(())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && self.remote.active()
        {
            let remote = self.remote.clone();
            self.remote.runtime.spawn(async move {
                if let Err(error) = remote.request(remote.session.close(id)).await {
                    log::debug!("SFTP close failed: {error}");
                }
            });
        }
    }
}
