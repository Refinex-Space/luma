use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
};
use tokio::task::spawn_blocking;

const DAMAGED: &str = "Invalid transfer recovery record";
const MAX_JOURNAL: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Journal {
    path: PathBuf,
    file: Arc<File>,
}

fn directory(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), UNSAFE);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    let metadata = path.symlink_metadata()?;
    ensure!(metadata.is_dir(), UNSAFE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.mode() & 0o077 == 0 && metadata.uid() == rustix::process::geteuid().as_raw(),
            UNSAFE
        );
    }
    Ok(())
}

fn validate_entry(plan: &Plan, item: &Item, index: usize) -> Result<()> {
    let source = &item.source;
    validate_path(&source.path, plan.origin == "local")?;
    validate_path(&item.target, plan.destination == "local")?;
    let parent = match item.parent {
        Some(parent) => {
            ensure!(parent < index, DAMAGED);
            let directory = plan.items.get(parent).context(DAMAGED)?;
            ensure!(
                directory.source.kind == Kind::Directory
                    && (directory.skip.is_none()
                        || directory.skip == Some(Skip::Excluded) && item.skip.is_some())
                    && source.path.parent() == Some(&directory.source.path),
                DAMAGED
            );
            &directory.target
        }
        None => {
            if plan.options.contents_only {
                let root = plan.roots.first().context(DAMAGED)?;
                ensure!(
                    plan.roots.len() == 1
                        && root.kind == Kind::Directory
                        && source.path.parent() == Some(&root.path),
                    DAMAGED
                );
            } else {
                ensure!(plan.roots.get(index) == Some(source), DAMAGED);
            }
            &plan.folder
        }
    };
    ensure!(item.target.parent() == Some(parent), DAMAGED);
    let requested = parent.join(source.path.file_name().context(DAMAGED)?);
    if item.target != requested {
        ensure!(
            plan.options.conflict == Conflict::KeepBoth && item.conflict,
            DAMAGED
        );
        let stem = item
            .target
            .file_stem()
            .and_then(OsStr::to_str)
            .context(DAMAGED)?;
        let suffix = stem
            .rsplit_once(" (")
            .and_then(|(_, suffix)| suffix.strip_suffix(')'))
            .context(DAMAGED)?;
        let number = suffix.parse::<usize>()?;
        ensure!(
            (1..=10_000).contains(&number) && alternate(&requested, number)? == item.target,
            DAMAGED
        );
    }
    if item.skip.is_none() {
        ensure!(matches!(source.kind, Kind::File | Kind::Directory), DAMAGED);
        ensure!(
            !crate::policy::is_staging_path(&source.path)
                && !crate::policy::is_staging_path(&item.target),
            DAMAGED
        );
        ensure!(
            (!crate::policy::private_path(&source.path)
                && !crate::policy::private_path(&item.target))
                || plan.options.include_sensitive,
            DAMAGED
        );
        if let Some(old) = &item.existing {
            ensure!(old.path == item.target && old.kind == source.kind, DAMAGED);
            if old.kind == Kind::File {
                ensure!(
                    plan.options.conflict == Conflict::Replace && item.previous_hash.is_some(),
                    DAMAGED
                );
            }
        }
    }
    Ok(())
}

fn validate_staging(previous: &ResultRow, state: &ResultRow) -> Result<()> {
    if let Some(nonce) = previous.temp {
        ensure!(previous.source_digest == state.source_digest, DAMAGED);
        ensure!(previous.identity == state.identity, DAMAGED);
        if state.temp.is_some_and(|next| next != nonce) {
            // A handoff must promote the last recorded candidate and retain
            // the old checkpoint. A stable local identity must never rotate.
            let (candidate, older) = previous.retained.split_last().context(DAMAGED)?;
            ensure!(
                previous.identity.is_none()
                    && state.outcome == Outcome::Partial
                    && state.temp == Some(*candidate)
                    && state.retained.split_last() == Some((&nonce, older)),
                DAMAGED
            );
            return Ok(());
        }
        if state.temp.is_none() {
            ensure!(
                matches!(state.outcome, Outcome::Verified | Outcome::Cancelled),
                DAMAGED
            );
        }
    }
    if previous.retained != state.retained {
        let (candidate, older) = state.retained.split_last().context(DAMAGED)?;
        ensure!(
            state.temp == previous.temp
                && state.identity.is_none()
                && Some(*candidate) != state.temp
                && !older.contains(candidate)
                && older == previous.retained,
            DAMAGED
        );
    }
    Ok(())
}

fn validate_plan(plan: &Plan) -> Result<()> {
    ensure!(
        !plan.origin.is_empty() && !plan.destination.is_empty(),
        DAMAGED
    );
    validate_path(&plan.folder, plan.destination == "local")?;
    ensure!(
        !plan.roots.is_empty() && plan.items.len() <= MAX_ENTRIES,
        DAMAGED
    );
    for root in &plan.roots {
        validate_path(&root.path, plan.origin == "local")?;
    }
    let mut targets = HashSet::new();
    let mut bytes = 0_u64;
    for (index, item) in plan.items.iter().enumerate() {
        validate_entry(plan, item, index)?;
        ensure!(
            targets.insert(path_key(&item.target, plan.destination == "local")),
            COLLISION
        );
        if item.skip.is_none() && item.source.kind == Kind::File {
            bytes = bytes.checked_add(item.source.size).context(DAMAGED)?;
        }
    }
    ensure!(bytes == plan.bytes, DAMAGED);
    Ok(())
}

impl Journal {
    pub(super) async fn create(directory_path: &Path, plan: Arc<Plan>) -> Result<Self> {
        let root = directory_path.to_owned();
        spawn_blocking(move || {
            directory(&root)?;
            let path = root.join(format!("{}.jsonl", plan.id));
            let mut temporary = tempfile::NamedTempFile::new_in(&root)?;
            let mut header = serde_json::to_vec(&*plan)?;
            header.push(b'\n');
            ensure!(header.len() as u64 <= MAX_JOURNAL / 2, JOURNAL_FAILED);
            temporary.write_all(&header)?;
            temporary.as_file().sync_all()?;
            temporary.as_file().try_lock()?;
            let file = temporary.persist_noclobber(&path)?;
            #[cfg(unix)]
            File::open(root)?.sync_all()?;
            Ok(Self {
                path,
                file: Arc::new(file),
            })
        })
        .await?
    }

    pub(super) async fn record(&self, index: usize, row: &ResultRow) -> Result<()> {
        let file = self.file.clone();
        let mut record = serde_json::to_vec(&(index, row))?;
        record.push(b'\n');
        spawn_blocking(move || {
            ensure!(
                file.metadata()?.len() + record.len() as u64 <= MAX_JOURNAL,
                JOURNAL_FAILED
            );
            (&*file).write_all(&record)?;
            file.sync_data()?;
            Ok(())
        })
        .await?
    }

    pub(super) async fn forget(self) -> Result<()> {
        spawn_blocking(move || {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let open = self.file.metadata()?;
                let entry = self.path.symlink_metadata()?;
                ensure!(
                    entry.is_file() && open.ino() == entry.ino() && open.dev() == entry.dev(),
                    UNSAFE
                );
            }
            fs::remove_file(self.path)?;
            Ok(())
        })
        .await?
    }

    fn load(path: PathBuf) -> Result<Batch> {
        let entry = path.symlink_metadata()?;
        ensure!(entry.is_file() && entry.len() <= MAX_JOURNAL, DAMAGED);
        let mut options = OpenOptions::new();
        options.read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(&path)?;
        file.try_lock()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file()
                    && metadata.nlink() == 1
                    && metadata.mode() & 0o077 == 0
                    && metadata.uid() == rustix::process::geteuid().as_raw(),
                UNSAFE
            );
        }
        let mut lines = BufReader::new(&file).lines();
        let header = lines.next().context(DAMAGED)??;
        let plan: Plan = serde_json::from_str(&header)?;
        ensure!(
            path.file_stem() == Some(OsStr::new(&plan.id.to_string())),
            DAMAGED
        );
        validate_plan(&plan)?;
        let mut batch = Batch::new(Arc::new(plan));
        for record in lines {
            let (index, mut state): (usize, ResultRow) = serde_json::from_str(&record?)?;
            let item = batch.plan.items.get(index).context(DAMAGED)?;
            let previous = batch.results.get_mut(index).context(DAMAGED)?;
            ensure!(
                item.skip.is_none()
                    && state.resumed_at <= state.confirmed
                    && state.confirmed <= item.source.size,
                DAMAGED
            );
            let file = item.source.kind == Kind::File;
            ensure!(state.confirmed >= previous.confirmed, DAMAGED);
            ensure!(!matches!(state.outcome, Outcome::Skipped(_)), DAMAGED);
            if !file {
                ensure!(
                    state.temp.is_none()
                        && state.retained.is_empty()
                        && !state.permissions_unconfirmed
                        && state.confirmed == 0
                        && !matches!(state.outcome, Outcome::Verified | Outcome::Partial),
                    DAMAGED
                );
            } else {
                let digest = |text: &Option<String>| {
                    text.as_ref().is_some_and(|value| {
                        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                };
                ensure!(state.outcome != Outcome::Written, DAMAGED);
                if state.temp.is_some() || state.confirmed != 0 {
                    ensure!(
                        digest(&state.digest) && digest(&state.source_digest),
                        DAMAGED
                    );
                }
                if matches!(state.outcome, Outcome::Partial | Outcome::Check)
                    || state.confirmed > 0
                        && matches!(state.outcome, Outcome::Failed | Outcome::Pending)
                {
                    ensure!(state.temp.is_some(), DAMAGED);
                }
                if matches!(state.outcome, Outcome::Verified | Outcome::Check) {
                    ensure!(
                        state.confirmed == item.source.size
                            && digest(&state.digest)
                            && state.source_digest == state.digest,
                        DAMAGED
                    );
                }
                validate_staging(previous, &state)?;
                if state.permissions_unconfirmed {
                    ensure!(state.outcome == Outcome::Verified, DAMAGED);
                    state.error = Some(PERMISSIONS_UNCONFIRMED.into());
                }
            }
            if previous.outcome == Outcome::Check {
                ensure!(
                    matches!(
                        state.outcome,
                        Outcome::Check | Outcome::Verified | Outcome::Written | Outcome::Failed
                    ),
                    DAMAGED
                );
            }
            ensure!(
                !matches!(
                    previous.outcome,
                    Outcome::Verified | Outcome::Written | Outcome::Cancelled
                ),
                DAMAGED
            );
            *previous = state;
        }
        batch.journal = Some(Self {
            path,
            file: Arc::new(file),
        });
        batch.restored = true;
        Ok(batch)
    }
}

pub async fn restore(root: PathBuf) -> Result<(Vec<Batch>, usize)> {
    spawn_blocking(move || {
        if !root.try_exists()? {
            return Ok((Vec::new(), 0));
        }
        directory(&root)?;
        let mut batches = Vec::new();
        let mut rejected = 0;
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path.extension() != Some(OsStr::new("jsonl")) {
                continue;
            }
            match Journal::load(path) {
                Ok(batch) => batches.push(batch),
                Err(_) => rejected += 1,
            }
        }
        batches.sort_unstable_by_key(|batch| std::cmp::Reverse(batch.plan.created));
        Ok((batches, rejected))
    })
    .await?
}
