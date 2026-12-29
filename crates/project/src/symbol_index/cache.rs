use super::FileSymbols;
use anyhow::{Result, ensure};
use collections::HashMap;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const VERSION: u32 = 6;
const FOOTER_SIZE: usize = 21;
type Directory = ((u32, Option<std::time::SystemTime>), Vec<(String, u64)>);

// All pending records refer to one open file, even if another window
// atomically replaces the cache while this root is still loading.
pub(super) struct StoredFile {
    file: Arc<Mutex<fs::File>>,
    offset: u64,
    size: usize,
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

fn version() -> (u32, Option<std::time::SystemTime>) {
    let built = std::env::current_exe()
        .and_then(fs::metadata)
        .and_then(|metadata| metadata.modified())
        .ok();
    (VERSION, built)
}

pub(super) fn load(path: &Path) -> HashMap<String, StoredFile> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return HashMap::default();
    };
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return HashMap::default();
    }
    let read = || -> Result<_> {
        let mut file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(
            (FOOTER_SIZE as u64..=MAX_CACHE_BYTES).contains(&size),
            "invalid cache size"
        );
        let mut footer = [0; FOOTER_SIZE];
        let end = file.seek(SeekFrom::End(-(FOOTER_SIZE as i64)))?;
        file.read_exact(&mut footer)?;
        let length = std::str::from_utf8(&footer)?.trim().parse::<u64>()?;
        ensure!(
            length <= end && end <= MAX_CACHE_BYTES,
            "invalid directory size"
        );
        let start = end - length;
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; usize::try_from(length)?];
        file.read_exact(&mut bytes)?;
        let (revision, directory): Directory = serde_json::from_slice(&bytes)?;
        if revision != version() {
            return Ok(HashMap::default());
        }
        let file = Arc::new(Mutex::new(file));
        let mut entries = HashMap::default();
        let mut offset = 0;
        for (name, size) in directory {
            // Lengths, never arbitrary offsets, keep the decoded byte budget
            // bounded even when a corrupt directory repeats the same record.
            ensure!(
                size > 0 && size <= start - offset,
                "invalid cache entry length"
            );
            let stored = StoredFile {
                file: file.clone(),
                offset,
                size: usize::try_from(size)?,
            };
            ensure!(
                entries.insert(name, stored).is_none(),
                "duplicate cache key"
            );
            offset += size;
        }
        ensure!(offset == start, "incomplete cache directory");
        Ok(entries)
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
        // A small tail directory makes first results independent of the
        // number of unrelated declarations. Each preceding line is a block.
        let mut directory = Vec::with_capacity(files.len());
        let mut bytes = Vec::new();
        let mut size = 0u64;
        for file in files {
            if !lease.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(());
            }
            bytes.clear();
            serde_json::to_writer(&mut bytes, file.data.as_ref())?;
            bytes.push(b'\n');
            size += bytes.len() as u64;
            if size > MAX_CACHE_BYTES {
                return Ok(());
            }
            writer.write_all(&bytes)?;
            directory.push((file.path.path.as_unix_str(), bytes.len() as u64));
        }
        bytes.clear();
        serde_json::to_writer(&mut bytes, &(version(), directory))?;
        bytes.push(b'\n');
        writer.write_all(&bytes)?;
        writeln!(writer, "{:20}", bytes.len())?;
        writer.flush()?;
    }
    if temp.as_file().metadata()?.len() <= MAX_CACHE_BYTES
        && lease.load(std::sync::atomic::Ordering::Acquire)
    {
        temp.persist(path)?;
    }
    Ok(())
}
