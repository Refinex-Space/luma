use std::{
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Result},
    os::unix::{
        ffi::OsStrExt,
        fs::FileExt,
        io::{IntoRawFd, OwnedFd},
    },
    path::{Component, Path, PathBuf},
};

use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};

use super::{Access, Entry, Kind};

fn directory(path: &Path) -> Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(target_os = "linux")]
    let flags = flags | OFlags::PATH;
    let mut current = fs::open("/", flags, Mode::empty())?;
    for (depth, component) in path.components().skip(1).enumerate() {
        let Component::Normal(name) = component else {
            return Err(ErrorKind::InvalidInput.into());
        };
        // macOS supplies /var/... as its default temporary directory. Resolve its
        // fixed system aliases without permitting arbitrary symlink traversal.
        if cfg!(target_os = "macos")
            && depth == 0
            && matches!(name.as_bytes(), b"var" | b"tmp" | b"etc")
        {
            current = fs::openat(&current, "private", flags, Mode::empty())?;
        }
        current = fs::openat(&current, name, flags, Mode::empty())?;
    }
    Ok(current)
}

fn parent(path: &Path) -> Result<(OwnedFd, &OsStr)> {
    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let parent = directory(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
    Ok((parent, name))
}

fn entry(path: PathBuf, info: Stat) -> Entry {
    Entry {
        path,
        kind: match FileType::from_raw_mode(info.st_mode) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Symlink,
            _ => Kind::Other,
        },
        mode: Some((info.st_mode as u32) & 0o7777),
        size: info.st_size.max(0) as u64,
        modified: Some(info.st_mtime),
        uid: Some(info.st_uid),
        gid: Some(info.st_gid),
    }
}

pub(super) fn stat(path: &Path) -> Result<Entry> {
    let info = if path == Path::new("/") {
        fs::fstat(directory(path)?)?
    } else {
        let (parent, name) = parent(path)?;
        fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?
    };
    Ok(entry(path.to_owned(), info))
}

pub(super) struct Directory {
    path: PathBuf,
    entries: Dir,
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let handle = fs::openat(
            directory(path)?,
            ".",
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            path: path.to_owned(),
            entries: Dir::new(handle)?,
        })
    }

    pub(super) fn read_batch(&mut self) -> Result<Vec<Entry>> {
        let mut batch = Vec::with_capacity(128);
        while let Some(next) = self.entries.read() {
            let next = next?;
            let name = next.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let info = match fs::statat(self.entries.fd()?, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(info) => info,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            batch.push(entry(
                self.path.join(OsStr::from_bytes(name.to_bytes())),
                info,
            ));
            if batch.len() == 128 {
                break;
            }
        }
        Ok(batch)
    }
}

pub(super) fn read_link(path: &Path) -> Result<PathBuf> {
    let (parent, name) = parent(path)?;
    let target = fs::readlinkat(parent, name, Vec::new())?;
    Ok(PathBuf::from(OsStr::from_bytes(target.to_bytes())))
}

pub(super) fn mkdir(path: &Path) -> Result<()> {
    let (parent, name) = parent(path)?;
    Ok(fs::mkdirat(parent, name, Mode::RWXU)?)
}

pub(super) fn remove(path: &Path, directory: bool) -> Result<()> {
    let (parent, name) = parent(path)?;
    let flags = if directory {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    Ok(fs::unlinkat(parent, name, flags)?)
}

pub(super) fn rename(from: &Path, to: &Path, replace: bool) -> Result<()> {
    let (source, old) = parent(from)?;
    let (destination, new) = parent(to)?;
    if replace {
        if from.parent() != to.parent() {
            return Err(ErrorKind::InvalidInput.into());
        }
        for name in [old, new] {
            let info = fs::statat(&source, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
        return Ok(fs::renameat(&source, old, &source, new)?);
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
    return Ok(fs::renameat_with(
        source,
        old,
        destination,
        new,
        fs::RenameFlags::NOREPLACE,
    )?);
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
    Err(ErrorKind::Unsupported.into())
}

pub(super) fn chmod(path: &Path, mode: u32) -> Result<()> {
    let (parent, name) = parent(path)?;
    let info = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !matches!(
        FileType::from_raw_mode(info.st_mode),
        FileType::RegularFile | FileType::Directory
    ) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mode = Mode::from_raw_mode(mode as _);
    #[cfg(target_vendor = "apple")]
    return Ok(fs::chmodat(parent, name, mode, AtFlags::SYMLINK_NOFOLLOW)?);
    #[cfg(not(target_vendor = "apple"))]
    {
        let handle = fs::openat(
            parent,
            name,
            OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::RDONLY,
            Mode::empty(),
        )?;
        let opened = fs::fstat(&handle)?;
        if info.st_ino != opened.st_ino || info.st_dev != opened.st_dev {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(fs::fchmod(handle, mode)?)
    }
}

pub(super) fn available_space(path: &Path) -> Result<Option<u64>> {
    let handle = match directory(path) {
        Ok(handle) => handle,
        Err(error)
            if error.kind() == ErrorKind::NotADirectory && stat(path)?.kind == Kind::File =>
        {
            parent(path)?.0
        }
        Err(error) => return Err(error),
    };
    let info = fs::fstatvfs(handle)?;
    Ok(info.f_bavail.checked_mul(info.f_frsize))
}

pub(super) fn open(path: &Path, access: Access) -> Result<File> {
    let (parent, name) = parent(path)?;
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let flags = flags
        | match access {
            Access::Read => OFlags::RDONLY,
            Access::Create => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            Access::Resume => OFlags::WRONLY,
        };
    let before = if access != Access::Create {
        let info = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile {
            return Err(ErrorKind::InvalidInput.into());
        }
        Some((info.st_dev, info.st_ino))
    } else {
        None
    };
    let file = fs::openat(parent, name, flags, Mode::RUSR | Mode::WUSR)?;
    let info = fs::fstat(&file)?;
    if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
        || before.is_some_and(|identity| identity != (info.st_dev, info.st_ino))
        || (access != Access::Read && info.st_nlink != 1)
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(file.into())
}

pub(super) fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> Result<usize> {
    file.read_at(bytes, offset)
}

pub(super) fn write_all_at(file: &File, bytes: &[u8], offset: u64) -> Result<()> {
    file.write_all_at(bytes, offset)
}

pub(super) fn close(file: File) -> Result<()> {
    // SAFETY: into_raw_fd transfers the sole remaining owner. Never retry close
    // after an error because the descriptor number may have been recycled.
    if unsafe { libc::close(file.into_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
