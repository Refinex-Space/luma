use super::FileSymbols;
use anyhow::Result;
use collections::HashMap;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const VERSION: u32 = 3;
type CachedIndex = (
    (u32, Option<std::time::SystemTime>),
    HashMap<String, FileSymbols>,
);

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn path(base: &Path, root: &Path) -> PathBuf {
    let mut hash = Sha256::new();
    // The platform cache is shared across profiles. Neither a worktree ID
    // (process-local) nor a project basename uniquely identifies these files.
    hash.update(paths::data_dir().as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(root.as_os_str().as_encoded_bytes());
    base.join(format!("{:x}.json", hash.finalize()))
}

fn version() -> (u32, Option<std::time::SystemTime>) {
    let built = std::env::current_exe()
        .and_then(fs::metadata)
        .and_then(|metadata| metadata.modified())
        .ok();
    (VERSION, built)
}

pub(super) fn load(path: &Path) -> HashMap<String, Arc<FileSymbols>> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return HashMap::default();
    };
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return HashMap::default();
    }
    let read = || -> Result<_> {
        let bytes = fs::read(path)?;
        let (revision, map): CachedIndex = serde_json::from_slice(&bytes)?;
        if revision != version() {
            return Ok(HashMap::default());
        }
        Ok(map
            .into_iter()
            .map(|(key, data)| (key, Arc::new(data)))
            .collect())
    };
    read().unwrap_or_else(|err| {
        log::warn!("Rebuilding unreadable local symbol cache: {err}");
        HashMap::default()
    })
}

pub(super) fn save(
    path: &Path,
    files: &[Arc<super::IndexedFile>],
    lease: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing symbol index directory"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        let entries = files
            .iter()
            .map(|file| (file.path.path.as_unix_str(), file.data.as_ref()))
            .collect::<HashMap<_, _>>();
        serde_json::to_writer(&mut writer, &(version(), entries))?;
        writer.flush()?;
    }
    if temp.as_file().metadata()?.len() <= MAX_CACHE_BYTES
        && lease.load(std::sync::atomic::Ordering::Acquire)
    {
        temp.persist(path)?;
    }
    Ok(())
}
