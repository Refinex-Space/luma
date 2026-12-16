use std::{
    fs::{self, File, Metadata, OpenOptions, ReadDir},
    io::{Error, ErrorKind, Result},
    os::windows::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, IntoRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    time::UNIX_EPOCH,
};

use windows_sys::Win32::{
    Foundation::CloseHandle,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, GetDiskFreeSpaceExW,
        GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    },
};

use super::{Access, Entry, Kind};

fn validate(path: &Path) -> Result<()> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(ErrorKind::InvalidInput.into());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || !matches!(components.next(), Some(Component::RootDir))
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    for component in components {
        let Component::Normal(name) = component else {
            return Err(ErrorKind::InvalidInput.into());
        };
        crate::transfer::validate_name(name, true).map_err(|_| ErrorKind::InvalidInput)?;
    }
    Ok(())
}

// Keep handles without FILE_SHARE_DELETE or FILE_SHARE_WRITE for the duration
// of the operation. Checking attributes alone leaves a junction swap window.
fn directory(path: &Path) -> Result<Vec<File>> {
    validate(path)?;
    let mut guards = Vec::new();
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&current)?;
        let metadata = handle.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        guards.push(handle);
    }
    Ok(guards)
}

fn parent(path: &Path) -> Result<Vec<File>> {
    validate(path)?;
    directory(path.parent().ok_or(ErrorKind::InvalidInput)?)
}

fn kind(metadata: &Metadata) -> Kind {
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Kind::Symlink
    } else if metadata.is_dir() {
        Kind::Directory
    } else if metadata.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

fn entry(path: PathBuf, metadata: Metadata) -> Entry {
    Entry {
        path,
        kind: kind(&metadata),
        mode: None,
        size: metadata.len(),
        modified: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64),
        uid: None,
        gid: None,
    }
}

pub(super) fn stat(path: &Path) -> Result<Entry> {
    let _guards = match path.parent() {
        Some(_) => parent(path)?,
        None => directory(path)?,
    };
    Ok(entry(path.to_owned(), fs::symlink_metadata(path)?))
}

pub(super) struct Directory {
    entries: ReadDir,
    _guards: Vec<File>,
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let guards = directory(path)?;
        Ok(Self {
            entries: fs::read_dir(path)?,
            _guards: guards,
        })
    }

    pub(super) fn read_batch(&mut self) -> Result<Vec<Entry>> {
        self.entries
            .by_ref()
            .take(128)
            .map(|item| {
                let item = item?;
                Ok(entry(item.path(), item.metadata()?))
            })
            .collect()
    }
}

pub(super) fn read_link(path: &Path) -> Result<PathBuf> {
    let _guards = parent(path)?;
    fs::read_link(path)
}

pub(super) fn mkdir(path: &Path) -> Result<()> {
    let _guards = parent(path)?;
    fs::create_dir(path)
}

pub(super) fn remove(path: &Path, directory: bool) -> Result<()> {
    let _guards = parent(path)?;
    if directory {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub(super) fn rename(from: &Path, to: &Path, replace: bool) -> Result<()> {
    let _source = parent(from)?;
    let _destination = parent(to)?;
    let flags = if replace {
        if from.parent() != to.parent()
            || stat(from)?.kind != Kind::File
            || stat(to)?.kind != Kind::File
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        MOVEFILE_REPLACE_EXISTING
    } else {
        0
    };
    let source = wide(from);
    let destination = wide(to);
    // SAFETY: both validated UTF-16 paths are NUL-terminated and live for this call.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

pub(super) fn chmod(_path: &Path, _mode: u32) -> Result<()> {
    Err(ErrorKind::Unsupported.into())
}

pub(super) fn available_space(path: &Path) -> Result<Option<u64>> {
    let folder = if stat(path)?.kind == Kind::File {
        path.parent().ok_or(ErrorKind::InvalidInput)?
    } else {
        path
    };
    let _guards = directory(folder)?;
    let folder = wide(folder);
    let mut available = 0;
    // SAFETY: the path is validated and NUL-terminated. Only the caller's free space is requested.
    if unsafe {
        GetDiskFreeSpaceExW(
            folder.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(Error::last_os_error());
    }
    Ok(Some(available))
}

pub(super) fn open(path: &Path, access: Access) -> Result<File> {
    let _guards = parent(path)?;
    let handle = OpenOptions::new()
        .read(access == Access::Read)
        .write(access != Access::Read)
        .create_new(access == Access::Create)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    if kind(&handle.metadata()?) != Kind::File {
        return Err(ErrorKind::InvalidInput.into());
    }
    if access != Access::Read {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file handle stays live and info is an initialized output buffer.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return Err(Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 {
            return Err(ErrorKind::InvalidInput.into());
        }
    }
    Ok(handle)
}

pub(super) fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> Result<usize> {
    file.seek_read(bytes, offset)
}

pub(super) fn write_all_at(file: &File, mut bytes: &[u8], mut offset: u64) -> Result<()> {
    while !bytes.is_empty() {
        let count = file.seek_write(bytes, offset)?;
        if count == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        bytes = &bytes[count..];
        offset += count as u64;
    }
    Ok(())
}

pub(super) fn close(file: File) -> Result<()> {
    // SAFETY: the last owner relinquishes the valid file handle exactly once.
    if unsafe { CloseHandle(file.into_raw_handle()) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}
