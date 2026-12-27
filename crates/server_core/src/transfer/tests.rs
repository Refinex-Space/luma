#[cfg(unix)]
#[path = "linux.rs"]
mod linux;

use super::*;
use std::fs;

struct Fixture {
    _root: tempfile::TempDir,
    source: PathBuf,
    target: PathBuf,
    recovery: PathBuf,
    local: Endpoint,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let parent = root.path().canonicalize()?;
        let source = parent.join("input");
        let target = parent.join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&target)?;
        Ok(Self {
            _root: root,
            source,
            target,
            recovery: parent.join("history"),
            local: Endpoint::local(),
        })
    }

    async fn plan(&self, options: Options) -> Result<Batch> {
        let root = current(&self.local, &self.source).await?;
        let plan = Plan::scan(
            &self.local,
            vec![root],
            &self.local,
            self.target.clone(),
            options,
            &Control::default(),
        )
        .await?;
        Ok(Batch::new(Arc::new(plan)))
    }

    async fn contents(&self, conflict: Conflict) -> Result<Batch> {
        self.plan(Options {
            conflict,
            contents_only: true,
            ..Default::default()
        })
        .await
    }

    async fn run(&self, batch: &mut Batch) -> Result<()> {
        batch
            .run(
                &self.local,
                &self.local,
                Some(&self.recovery),
                &Control::default(),
            )
            .await
    }

    async fn recover(&self) -> Result<Batch> {
        let (mut batches, rejected) = restore(self.recovery.clone()).await?;
        assert_eq!(rejected, 0);
        assert_eq!(batches.len(), 1);
        batches.pop().context("missing batch")
    }

    async fn partial(&self) -> Result<Batch> {
        fs::write(self.source.join("large.bin"), vec![0x34; BLOCK * 20 + 1])?;
        let mut batch = self.contents(Conflict::Skip).await?;
        let control = Control::default();
        {
            let task = batch.run(&self.local, &self.local, Some(&self.recovery), &control);
            let pause = async {
                while control.confirmed.load(Ordering::Relaxed) == 0 {
                    tokio::task::yield_now().await;
                }
                control.pause();
            };
            tokio::pin!(task);
            tokio::select! {
                result = &mut task => { result?; bail!("unexpected completion"); }
                _ = pause => task.await?,
            }
        }
        Ok(batch)
    }
}

#[test]
fn revoking_a_transfer_invalidates_already_queued_file_creations() {
    use std::sync::atomic::AtomicBool;

    let live = Arc::new(AtomicBool::new(true));
    let control = Control::with_liveness(Arc::new({
        let live = live.clone();
        move || live.load(Ordering::Acquire)
    }));
    let queued = control.create_guard();
    assert!(control.check().is_ok());
    live.store(false, Ordering::Release);
    assert!(queued().is_err());
    assert!(control.check().is_err());
    assert!(control.cancelled());
    assert!(Control::default().create_guard()().is_ok());
}

#[test]
fn mapping_rejects_device_names_and_normalization_collisions() {
    for name in [
        "../a",
        ".",
        "/tmp",
        "NUL.txt",
        "COM2",
        "x:y",
        r"some\name",
        "test.",
    ] {
        assert!(validate_name(OsStr::new(name), true).is_err(), "{name}");
    }
    assert_eq!(
        path_key(Path::new("É"), true),
        path_key(Path::new("e\u{301}"), true)
    );
    assert_ne!(
        path_key(Path::new("É"), false),
        path_key(Path::new("e\u{301}"), false)
    );
}

#[tokio::test]
async fn copies_empty_directories_files_and_skips_sensitive_and_links() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.source.join("empty"))?;
    fs::write(fixture.source.join("a b"), b"")?;
    fs::write(fixture.source.join(".env"), b"test")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&fixture.source, fixture.source.join("loop"))?;
    let mut batch = fixture.plan(Options::default()).await?;
    fixture.run(&mut batch).await?;
    let folder = fixture.target.join("input");
    assert!(folder.join("empty").is_dir());
    assert_eq!(fs::metadata(folder.join("a b"))?.len(), 0);
    assert!(!folder.join(".env").exists());
    assert!(!folder.join("loop").exists());
    assert!(
        batch
            .results
            .iter()
            .any(|row| row.outcome == Outcome::Verified)
    );
    let manifest = String::from_utf8(batch.manifest()?)?;
    assert!(!manifest.contains(fixture.source.to_string_lossy().as_ref()));
    assert!(!manifest.contains(fixture.target.to_string_lossy().as_ref()));
    assert!(manifest.contains("Verified"));
    drop(batch);
    let recovered = fixture.recover().await?;
    assert!(recovered.restored);
    recovered.forget().await?;
    assert_eq!(fs::read_dir(fixture.recovery)?.count(), 0);
    assert!(folder.join("empty").is_dir());
    Ok(())
}

#[tokio::test]
async fn new_target_appears_after_scan_and_only_failures_are_retried() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("first"), b"first")?;
    fs::write(fixture.source.join("other"), b"other")?;
    let mut batch = fixture.contents(Conflict::Skip).await?;
    let target = fixture.target.join("first");
    fs::write(&target, b"concurrent")?;
    fixture.run(&mut batch).await?;
    assert_eq!(fs::read(&target)?, b"concurrent");
    assert_eq!(
        batch
            .results
            .iter()
            .filter(|row| row.outcome == Outcome::Failed)
            .count(),
        1
    );
    fs::remove_file(&target)?;
    fs::write(fixture.target.join("other"), b"taken over")?;
    fixture.run(&mut batch).await?;
    assert_eq!(fs::read(&target)?, b"first");
    assert_eq!(fs::read(fixture.target.join("other"))?, b"taken over");
    Ok(())
}

#[tokio::test]
async fn replacement_compares_content_and_keep_both_is_exclusive() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.target.join("notes.txt");
    fs::write(&path, b"old")?;
    fs::write(fixture.source.join("notes.txt"), b"new")?;
    let mut skip = fixture.contents(Conflict::Skip).await?;
    fixture.run(&mut skip).await?;
    assert_eq!(fs::read(&path)?, b"old");
    let mut keep = fixture.contents(Conflict::KeepBoth).await?;
    fixture.run(&mut keep).await?;
    assert_eq!(fs::read(fixture.target.join("notes (1).txt"))?, b"new");
    let mut stale = fixture.contents(Conflict::Replace).await?;
    fs::write(&path, b"xyz")?;
    fixture.run(&mut stale).await?;
    assert_eq!(fs::read(&path)?, b"xyz");
    assert_eq!(
        stale.results.first().context("result")?.outcome,
        Outcome::Failed
    );
    let mut replace = fixture.contents(Conflict::Replace).await?;
    fixture.run(&mut replace).await?;
    assert_eq!(fs::read(&path)?, b"new");
    let identical = fixture
        .plan(Options {
            conflict: Conflict::Replace,
            contents_only: true,
            compare: true,
            ..Default::default()
        })
        .await?;
    assert_eq!(
        identical.plan.items.first().context("item")?.same,
        Some(true)
    );
    Ok(())
}

#[tokio::test]
async fn pause_restore_and_verify_contiguous_offset() -> Result<()> {
    let fixture = Fixture::new()?;
    let batch = fixture.partial().await?;
    let row = batch.results.first().context("row")?;
    assert_eq!(row.outcome, Outcome::Partial);
    assert!(row.confirmed >= BLOCK as u64 && row.confirmed < batch.plan.bytes);
    assert!(!fixture.target.join("large.bin").exists());
    drop(batch);
    let mut batch = fixture.recover().await?;
    assert!(batch.confirmed() >= BLOCK as u64);
    let resumed = batch.confirmed();
    fixture.run(&mut batch).await?;
    assert_eq!(
        batch.results.first().context("resumed")?.resumed_at,
        resumed
    );
    assert_eq!(
        fs::read(fixture.source.join("large.bin"))?,
        fs::read(fixture.target.join("large.bin"))?
    );
    Ok(())
}

#[tokio::test]
async fn corrupted_partial_is_neither_resumed_nor_deleted() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    let item = batch.plan.items.first().context("item")?;
    let row = batch.results.first().context("row")?;
    let path = row.temporary(item).context("temporary")?;
    let replacement = vec![0x98; row.confirmed as usize];
    fs::write(&path, &replacement)?;
    fixture.run(&mut batch).await?;
    assert_eq!(
        batch.results.first().context("result")?.outcome,
        Outcome::Failed
    );
    batch.cancel(Some(&fixture.local)).await?;
    assert_eq!(fs::read(path)?, replacement);
    assert!(!fixture.target.join("large.bin").exists());
    Ok(())
}

#[tokio::test]
async fn cancel_cleans_owned_partial_only() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    let unrelated = fixture.target.join(".luma-transfer-other.part");
    fs::write(&unrelated, b"other")?;
    batch.cancel(Some(&fixture.local)).await?;
    #[cfg(unix)]
    assert_eq!(fs::read_dir(&fixture.target)?.count(), 1);
    #[cfg(windows)]
    {
        let item = batch.plan.items.first().context("item")?;
        let row = batch.results.first().context("result")?;
        assert!(row.identity.is_none());
        assert!(row.temporary(item).context("temporary")?.is_file());
        assert_eq!(fs::read_dir(&fixture.target)?.count(), 2);
    }
    assert_eq!(fs::read(unrelated)?, b"other");
    assert_eq!(
        batch.results.first().context("result")?.outcome,
        Outcome::Cancelled
    );
    Ok(())
}

#[tokio::test]
async fn lost_commit_acknowledgement_is_reconciled_without_replay() -> Result<()> {
    let fixture = Fixture::new()?;
    let payload = b"approved replacement";
    fs::write(fixture.source.join("artifact"), payload)?;
    let target = fixture.target.join("artifact");
    fs::write(&target, b"old")?;
    let batch = fixture.contents(Conflict::Replace).await?;
    let record = Journal::create(&fixture.recovery, batch.plan.clone()).await?;
    let item = batch.plan.items.first().context("item")?;
    let row = ResultRow {
        outcome: Outcome::Check,
        temp: Some(Uuid::new_v4()),
        retained: Vec::new(),
        source_digest: Some(hex::encode(Sha256::digest(payload))),
        permissions_unconfirmed: false,
        owned: true,
        identity: None,
        confirmed: item.source.size,
        resumed_at: 0,
        digest: Some(hex::encode(Sha256::digest(payload))),
        error: None,
    };
    let temporary = row.temporary(item).context("temporary")?;
    fs::write(&temporary, payload)?;
    record.record(0, &row).await?;
    fixture.local.rename(&temporary, &target, true).await?;
    drop(record);
    let mut batch = fixture.recover().await?;
    assert_eq!(
        batch.results.first().context("row")?.outcome,
        Outcome::Check
    );
    fs::write(&target, b"edited later")?;
    fixture.run(&mut batch).await?;
    batch.reconcile(&fixture.local, &Control::default()).await?;
    assert_eq!(fs::read(&target)?, b"edited later");
    assert_eq!(
        batch.results.first().context("row")?.outcome,
        Outcome::Check
    );
    fs::write(&target, payload)?;
    batch.reconcile(&fixture.local, &Control::default()).await?;
    assert_eq!(
        batch.results.first().context("row")?.outcome,
        Outcome::Verified
    );
    Ok(())
}

#[tokio::test]
async fn forged_recovery_cannot_redirect_a_target() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("artifact"), b"content")?;
    let batch = fixture.contents(Conflict::Skip).await?;
    let mut plan = Arc::try_unwrap(batch.plan).map_err(|_| anyhow::anyhow!("shared plan"))?;
    plan.items.first_mut().context("item")?.target = fixture.source.join("elsewhere");
    let journal = Journal::create(&fixture.recovery, Arc::new(plan)).await?;
    drop(journal);
    let (accepted, rejected) = restore(fixture.recovery).await?;
    assert!(accepted.is_empty());
    assert_eq!(rejected, 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn parent_replaced_by_link_cannot_escape_destination() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = fixture.source.join("outside");
    fs::create_dir(&outside)?;
    fs::write(fixture.source.join("file"), b"x")?;
    let mut batch = fixture.contents(Conflict::Skip).await?;
    fs::remove_dir(&fixture.target)?;
    std::os::unix::fs::symlink(&outside, &fixture.target)?;
    assert!(fixture.run(&mut batch).await.is_err());
    assert!(!outside.join("file").exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn two_independent_sftp_sessions_relay_and_reject_identity_drift() -> Result<()> {
    let fixture = Fixture::new()?;
    let connect = |id: &str| {
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&fixture.source);
        Endpoint::connect(command, id.into(), "server".into())
    };
    let first = connect("source:1").await?;
    let second = connect("target:1").await?;
    let changed = connect("target:2").await?;
    let payload = vec![0x62; BLOCK * 5 + 129];
    fs::write(fixture.source.join("data"), &payload)?;
    let roots = vec![current(&first, &fixture.source).await?];
    let plan = Plan::scan(
        &first,
        roots,
        &second,
        fixture.target.clone(),
        Options::default(),
        &Control::default(),
    )
    .await?;
    let mut batch = Batch::new(Arc::new(plan));
    assert!(
        batch
            .run(&first, &changed, None, &Control::default())
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(&fixture.target)?.count(), 0);
    batch
        .run(&first, &second, None, &Control::default())
        .await?;
    assert_eq!(fs::read(fixture.target.join("input/data"))?, payload);
    first.close();
    second.close();
    changed.close();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn matching_bytes_are_not_enough_to_resume_or_remove_another_inode() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    let item = batch.plan.items.first().context("item")?;
    let row = batch.results.first().context("row")?;
    let path = row.temporary(item).context("temporary")?;
    let moved = fixture.target.join("saved");
    fs::rename(&path, &moved)?;
    fs::copy(&moved, &path)?;
    fixture.run(&mut batch).await?;
    assert_eq!(
        batch.results.first().context("result")?.outcome,
        Outcome::Failed
    );
    batch.cancel(Some(&fixture.local)).await?;
    assert_eq!(fs::read(path)?, fs::read(moved)?);
    assert!(!fixture.target.join("large.bin").exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn resume_after_sftp_disconnect_compares_staged_and_source_prefixes() -> Result<()> {
    let fixture = Fixture::new()?;
    let connect = || {
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&fixture.target);
        Endpoint::connect(command, "target:1".into(), "server".into())
    };
    let payload = vec![0x39; BLOCK * 25 + 1];
    let source = fixture.source.join("large");
    fs::write(&source, &payload)?;
    let destination = connect().await?;
    let plan = Plan::scan(
        &fixture.local,
        vec![current(&fixture.local, &source).await?],
        &destination,
        fixture.target.clone(),
        Options::default(),
        &Control::default(),
    )
    .await?;
    let mut batch = Batch::new(Arc::new(plan));
    let control = Control::default();
    {
        let task = batch.run(
            &fixture.local,
            &destination,
            Some(&fixture.recovery),
            &control,
        );
        tokio::pin!(task);
        tokio::select! {
            result = &mut task => { result?; bail!("unexpected completion"); }
            _ = async { while control.confirmed.load(Ordering::Relaxed) == 0 { tokio::task::yield_now().await; } } => {
                destination.close();
                task.await?;
            }
        }
    }
    assert!(batch.confirmed() > 0 && batch.confirmed() < batch.plan.bytes);
    assert!(!fixture.target.join("large").exists());
    drop(batch);
    let mut recovered = fixture.recover().await?;
    let destination = connect().await?;
    recovered
        .run(
            &fixture.local,
            &destination,
            Some(&fixture.recovery),
            &Control::default(),
        )
        .await?;
    assert_eq!(fs::read(fixture.target.join("large"))?, payload);
    destination.close();
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sftp_read_only_and_missing_replace_capability_preserve_existing_file() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    let source = fixture.source.join("config");
    let target = fixture.target.join("config");
    fs::write(&source, b"approved update")?;
    fs::write(&target, b"old settings")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    for flags in [&["-R"][..], &["-P", "posix-rename"][..]] {
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&fixture.target).args(flags);
        let destination = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
        let plan = Plan::scan(
            &fixture.local,
            vec![current(&fixture.local, &source).await?],
            &destination,
            fixture.target.clone(),
            Options {
                conflict: Conflict::Replace,
                ..Default::default()
            },
            &Control::default(),
        )
        .await?;
        let mut batch = Batch::new(Arc::new(plan));
        batch
            .run(
                &fixture.local,
                &destination,
                Some(&fixture.recovery),
                &Control::default(),
            )
            .await?;
        assert!(matches!(
            batch.results.first().context("result")?.outcome,
            Outcome::Failed | Outcome::Check
        ));
        assert_eq!(fs::read(&target)?, b"old settings");
        if flags.contains(&"posix-rename") {
            let item = batch.plan.items.first().context("item")?;
            let row = batch.results.first().context("row")?;
            let stage = row.temporary(item).context("stage")?;
            assert_eq!(fs::metadata(stage)?.permissions().mode() & 0o777, 0o600);
        }
        destination.close();
    }
    Ok(())
}

#[tokio::test]
async fn incomplete_or_changed_source_aborts_before_publish() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    fs::write(fixture.source.join("large.bin"), b"changed")?;
    fixture.run(&mut batch).await?;
    let row = batch.results.first().context("row")?;
    assert_eq!(row.outcome, Outcome::Failed);
    assert!(!fixture.target.join("large.bin").exists());
    Ok(())
}

#[tokio::test]
async fn resume_detects_same_length_change_beyond_the_acknowledged_prefix() -> Result<()> {
    use std::io::{Seek as _, Write as _};
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    let path = fixture.source.join("large.bin");
    let mut source = fs::OpenOptions::new().write(true).open(&path)?;
    let modified = source.metadata()?.modified()?;
    source.seek(std::io::SeekFrom::End(-1))?;
    source.write_all(b"x")?;
    source.set_modified(modified)?;
    drop(source);
    fixture.run(&mut batch).await?;
    let row = batch.results.first().context("row")?;
    assert_eq!(row.outcome, Outcome::Failed);
    assert!(!fixture.target.join("large.bin").exists());
    Ok(())
}

#[ignore = "writes over 4 GiB to an isolated temporary directory"]
#[tokio::test]
async fn stress_full_transfer_beyond_four_gibibytes() -> Result<()> {
    use std::io::{Read as _, Seek as _, Write as _};

    let started = Instant::now();
    let fixture = Fixture::new()?;
    let path = fixture.source.join("large");
    let boundary = 1_u64 << 32;
    let length = boundary + 257;
    let mut input = fs::File::create(&path)?;
    input.set_len(length)?;
    input.write_all(b"start")?;
    input.seek(std::io::SeekFrom::Start(boundary - 6))?;
    input.write_all(b"before-after")?;
    input.seek(std::io::SeekFrom::End(-3))?;
    input.write_all(b"end")?;
    input.sync_all()?;
    drop(input);
    let mut batch = fixture.contents(Conflict::Skip).await?;
    assert_eq!(batch.plan.bytes, length);
    let copying = Instant::now();
    fixture.run(&mut batch).await?;
    let copied = copying.elapsed();
    let row = batch.results.first().context("result")?;
    assert_eq!(row.outcome, Outcome::Verified);
    assert_eq!(row.confirmed, length);
    let mut result = fs::File::open(fixture.target.join("large"))?;
    assert_eq!(result.metadata()?.len(), length);
    let mut block = vec![0u8; 128 * 1024];
    let mut digest = Sha256::new();
    loop {
        let count = result.read(&mut block)?;
        if count == 0 {
            break;
        }
        digest.update(block.get(..count).context("short block")?);
    }
    let checksum = hex::encode(digest.finalize());
    assert_eq!(row.digest.as_ref(), Some(&checksum));
    assert_eq!(row.source_digest.as_ref(), Some(&checksum));
    result.seek(std::io::SeekFrom::Start(boundary - 6))?;
    let mut marker = [0; 12];
    result.read_exact(&mut marker)?;
    assert_eq!(&marker, b"before-after");
    drop(result);
    batch.forget().await?;
    fixture._root.close()?;
    eprintln!(
        "bytes={length} confirmed={length} source_sha256=staged_sha256=final_sha256={checksum} copy_and_verify={copied:?} elapsed_with_reread={:?} cleanup=ok",
        started.elapsed()
    );
    Ok(())
}

#[ignore = "creates and removes 100,000 files in an isolated temporary directory"]
#[tokio::test]
async fn stress_preflight_one_hundred_thousand_items() -> Result<()> {
    const COUNT: usize = 100_000;
    let started = Instant::now();
    let fixture = Fixture::new()?;
    for index in 0..COUNT {
        fs::File::create(fixture.source.join(format!("object-{index:06}")))?;
    }
    let scanning = Instant::now();
    let batch = fixture.plan(Options::default()).await?;
    let scan = scanning.elapsed();
    assert_eq!(batch.plan.items.len(), COUNT + 1);
    assert_eq!(batch.plan.bytes, 0);
    assert!(batch.plan.items.iter().all(|item| item.skip.is_none()));
    assert_eq!(fs::read_dir(&fixture.target)?.count(), 0);
    drop(batch);
    fixture._root.close()?;
    eprintln!(
        "files={COUNT} empty_directories=0 items_including_root={} preflight={scan:?} target_writes_before_confirmation=0 elapsed_with_creation_and_removal={:?} cleanup=ok",
        COUNT + 1,
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn forged_offsets_without_a_staging_file_are_not_accepted() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("artifact"), b"content")?;
    let mut batch = fixture.contents(Conflict::Skip).await?;
    let journal = Journal::create(&fixture.recovery, batch.plan.clone()).await?;
    let row = batch.results.first_mut().context("row")?;
    row.outcome = Outcome::Partial;
    row.confirmed = 4;
    journal.record(0, row).await?;
    drop(journal);
    let (accepted, rejected) = restore(fixture.recovery).await?;
    assert!(accepted.is_empty());
    assert_eq!(rejected, 1);
    Ok(())
}

#[tokio::test]
async fn staging_names_stay_out_of_recursive_transfers() -> Result<()> {
    let fixture = Fixture::new()?;
    let legacy = format!(".luma-{}.tmp", Uuid::new_v4());
    for name in [&*legacy, ".luma-edit-draft.tmp", ".luma-transfer-old.part"] {
        fs::write(fixture.source.join(name), b"draft")?;
    }
    fs::write(fixture.source.join("normal"), b"ok")?;
    let mut batch = fixture
        .plan(Options {
            contents_only: true,
            include_sensitive: true,
            ..Default::default()
        })
        .await?;
    fixture.run(&mut batch).await?;
    assert_eq!(fs::read(fixture.target.join("normal"))?, b"ok");
    assert_eq!(fs::read_dir(&fixture.target)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn cancellation_after_opening_input_prevents_staging() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("payload"), b"data")?;
    let mut batch = fixture.contents(Conflict::Skip).await?;
    let item = batch.plan.items.first().context("item")?;
    let control = Control::default();
    let mut copy = CopyItem {
        source: &fixture.local,
        destination: &fixture.local,
        item,
        index: 0,
        row: batch.results.first_mut().context("row")?,
        control: &control,
        journal: None,
    };
    let input = fixture.local.open_read(&item.source.path).await?;
    control.cancel();
    assert!(copy.open_staging(&input).await.is_err());
    assert_eq!(fs::read_dir(&fixture.target)?.count(), 0);
    input.close().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sftp_same_content_replacement_is_neither_resumed_in_place_nor_deleted() -> Result<()> {
    for resume in [true, false] {
        let fixture = Fixture::new()?;
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&fixture.target);
        let destination = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
        let payload: Vec<_> = (0..BLOCK * 25 + 19).map(|n| (n % 251) as u8).collect();
        let source = fixture.source.join("large");
        fs::write(&source, &payload)?;
        let plan = Plan::scan(
            &fixture.local,
            vec![current(&fixture.local, &source).await?],
            &destination,
            fixture.target.clone(),
            Options::default(),
            &Control::default(),
        )
        .await?;
        let mut batch = Batch::new(Arc::new(plan));
        let control = Control::default();
        {
            let task = batch.run(
                &fixture.local,
                &destination,
                Some(&fixture.recovery),
                &control,
            );
            tokio::pin!(task);
            tokio::select! {
                result = &mut task => { result?; bail!("unexpected completion"); }
                _ = async { while control.confirmed.load(Ordering::Relaxed) == 0 { tokio::task::yield_now().await; } } => {
                    control.pause();
                    task.await?;
                }
            }
        }
        let item = batch.plan.items.first().context("item")?;
        let partial = batch
            .results
            .first()
            .context("result")?
            .temporary(item)
            .context("temporary")?;
        let moved = fixture.target.join("saved");
        fs::rename(&partial, &moved)?;
        fs::copy(&moved, &partial)?;
        if resume {
            drop(batch);
            batch = fixture.recover().await?;
            let confirmed = batch.confirmed();
            let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
            command.current_dir(&fixture.target).args(["-P", "write"]);
            let denied = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
            batch
                .run(
                    &fixture.local,
                    &denied,
                    Some(&fixture.recovery),
                    &Control::default(),
                )
                .await?;
            denied.close();
            drop(batch);
            batch = fixture.recover().await?;
            assert_eq!(batch.confirmed(), confirmed);
            let row = batch.results.first().context("row")?;
            let item = batch.plan.items.first().context("item")?;
            assert_eq!(row.outcome, Outcome::Failed);
            assert_eq!(row.temporary(item), Some(partial.clone()));
            let interrupted = row
                .retained_temporaries(item)
                .next()
                .context("interrupted")?;
            assert_eq!(fs::metadata(&interrupted)?.len(), 0);
            let control = Control::default();
            batch
                .run(
                    &fixture.local,
                    &destination,
                    Some(&fixture.recovery),
                    &control,
                )
                .await?;
            assert_eq!(control.confirmed.load(Ordering::Relaxed), batch.plan.bytes);
            let row = batch.results.first().context("row")?;
            let item = batch.plan.items.first().context("item")?;
            assert_eq!(
                row.retained_temporaries(item).collect::<Vec<_>>(),
                vec![interrupted, partial.clone()]
            );
            assert_eq!(fs::read(fixture.target.join("large"))?, payload);
        } else {
            batch.cancel(Some(&destination)).await?;
            assert!(!fixture.target.join("large").exists());
        }
        assert!(partial.is_file(), "the unowned file disappeared");
        assert_eq!(fs::read(&partial)?, fs::read(&moved)?);
        drop(batch);
        let restored = fixture.recover().await?;
        let manifest = String::from_utf8(restored.manifest()?)?;
        assert!(
            manifest.contains(
                partial
                    .file_name()
                    .context("filename")?
                    .to_str()
                    .context("utf8")?
            )
        );
        assert!(!manifest.contains(fixture.target.to_string_lossy().as_ref()));
        destination.close();
    }
    Ok(())
}

#[tokio::test]
async fn reordered_short_reads_are_bounded_contiguous_and_cross_the_u32_boundary() -> Result<()> {
    use std::cell::Cell;
    let control = Control::default();
    let gate = tokio::sync::Notify::new();
    let later = tokio::sync::Notify::new();
    let start = (1_u64 << 32) - 23;
    let end = start + (READ_WINDOW * 3 * BLOCK + 177) as u64;
    let requested = Cell::new(0);
    let active = Cell::new(0);
    let peak = Cell::new(0);
    let read = |offset: u64, length: usize| {
        let (requested, active, peak, gate, later) = (&requested, &active, &peak, &gate, &later);
        async move {
            assert!(offset >= start && offset + length as u64 <= end);
            if (offset - start).is_multiple_of(BLOCK as u64) {
                requested.set(requested.get() + 1);
            }
            active.set(active.get() + 1);
            peak.set(peak.get().max(active.get()));
            if offset == start {
                gate.notified().await;
            } else if (offset - start).is_multiple_of(BLOCK as u64)
                && offset - start < (BLOCK * READ_WINDOW) as u64
            {
                later.notified().await;
            }
            active.set(active.get() - 1);
            let count = length.min(if offset == start { 1 } else { 997 });
            Ok((offset..offset + count as u64)
                .map(|position| (position % 251) as u8)
                .collect())
        }
    };
    let mut stream = std::pin::pin!(ordered_blocks(start, end, false, &control, read));
    // Keep only the first response pending. Even after every other slot
    // finishes, the next window must not start or emit out of order.
    assert!(futures::poll!(stream.next()).is_pending());
    assert_eq!(active.get(), READ_WINDOW);
    later.notify_waiters();
    assert!(futures::poll!(stream.next()).is_pending());
    assert_eq!(active.get(), 1);
    assert_eq!(requested.get(), READ_WINDOW);
    assert_eq!(peak.get(), READ_WINDOW);
    gate.notify_one();
    let mut offset = start;
    while let Some(block) = stream.next().await {
        let block = block?;
        assert_eq!(block.len(), BLOCK.min((end - offset) as usize));
        for byte in block {
            assert_eq!(byte, (offset % 251) as u8);
            offset += 1;
        }
    }
    assert_eq!(offset, end);
    assert_eq!(peak.get(), READ_WINDOW);
    Ok(())
}

#[tokio::test]
async fn cancellation_during_delayed_reads_stops_short_read_retries_and_writes() -> Result<()> {
    use std::cell::Cell;
    let control = Control::default();
    let calls = Cell::new(0);
    let writes = Cell::new(0);
    let gate = tokio::sync::Notify::new();
    let read = |_: u64, _: usize| async {
        calls.set(calls.get() + 1);
        gate.notified().await;
        Ok(vec![0])
    };
    let end = (BLOCK * 3 * READ_WINDOW) as u64;
    let mut stream = std::pin::pin!(ordered_blocks(0, end, false, &control, read));
    let mut copy = std::pin::pin!(async {
        while let Some(block) = stream.next().await {
            block?;
            writes.set(writes.get() + 1);
        }
        Ok::<_, anyhow::Error>(())
    });
    assert!(futures::poll!(&mut copy).is_pending());
    assert_eq!(calls.get(), READ_WINDOW);
    control.cancel();
    gate.notify_waiters();
    assert_eq!(
        copy.await.expect_err("interrupted").to_string(),
        INTERRUPTED
    );
    assert_eq!(calls.get(), READ_WINDOW);
    assert_eq!(writes.get(), 0);
    Ok(())
}

#[tokio::test]
async fn tiny_read_limits_are_supported_but_truncated_or_oversized_reads_fail() -> Result<()> {
    let control = Control::default();
    let read = |offset: u64, _: usize| async move { Ok(vec![offset as u8]) };
    let mut stream = std::pin::pin!(ordered_blocks(0, 313, false, &control, read));
    assert_eq!(
        stream.next().await.context("block")??,
        (0..313).map(|offset| offset as u8).collect::<Vec<_>>()
    );
    for invalid in [0, 32] {
        let read = |_, _| async { Ok(vec![0; invalid]) };
        let mut stream = std::pin::pin!(ordered_blocks(0, 31, false, &control, read));
        assert!(stream.next().await.context("block")?.is_err());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn cancelling_during_sftp_path_checks_prevents_creation_and_publication() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
    command.current_dir(&fixture.target);
    let destination = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
    let path = fixture.target.join("pending");
    let control = Control::default();
    let mut mkdir = std::pin::pin!(destination.transfer_mkdir(&path, || control.check()));
    assert!(futures::poll!(&mut mkdir).is_pending());
    control.cancel();
    assert_eq!(
        mkdir.await.expect_err("interrupted").to_string(),
        INTERRUPTED
    );
    assert!(!path.exists());

    let control = Control::default();
    let mut create = std::pin::pin!(destination.create_staging(&path, control.create_guard()));
    assert!(futures::poll!(&mut create).is_pending());
    control.cancel();
    assert_eq!(
        create.await.err().context("interrupted")?.to_string(),
        INTERRUPTED
    );
    assert!(!path.exists());

    let stage = fixture.target.join("stage");
    fs::write(&stage, b"new")?;
    for replace in [false, true] {
        if replace {
            fs::write(&path, b"old")?;
        }
        let control = Control::default();
        let mut rename =
            std::pin::pin!(destination.transfer_rename(&stage, &path, replace, || control.check()));
        assert!(futures::poll!(&mut rename).is_pending());
        control.cancel();
        assert_eq!(
            rename.await.expect_err("interrupted").to_string(),
            INTERRUPTED
        );
        assert_eq!(fs::read(&stage)?, b"new");
        if replace {
            assert_eq!(fs::read(&path)?, b"old");
        } else {
            assert!(!path.exists());
        }
    }
    destination.close();
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sftp_replacement_restores_mode_via_the_original_handle() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    let target = fixture.target.join("code");
    let source = fixture.source.join("code");
    let payload = vec![0x71; BLOCK * (READ_WINDOW * 2 + 1) + 907];
    fs::write(&source, &payload)?;
    fs::write(&target, b"old")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o751))?;
    let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
    command.current_dir(&fixture.target);
    let destination = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
    let plan = Plan::scan(
        &fixture.local,
        vec![current(&fixture.local, &source).await?],
        &destination,
        fixture.target.clone(),
        Options {
            conflict: Conflict::Replace,
            ..Default::default()
        },
        &Control::default(),
    )
    .await?;
    let mut batch = Batch::new(Arc::new(plan));
    batch
        .run(
            &fixture.local,
            &destination,
            Some(&fixture.recovery),
            &Control::default(),
        )
        .await?;
    let row = batch.results.first().context("row")?;
    assert_eq!(row.outcome, Outcome::Verified);
    assert_eq!(row.error, None);
    assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o751);
    assert_eq!(fs::read(&target)?, payload);
    destination.close();
    Ok(())
}

#[tokio::test]
async fn recovery_cannot_rotate_to_an_unrecorded_temporary_file() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut batch = fixture.partial().await?;
    let row = batch.results.first_mut().context("row")?;
    let previous = row.temp.replace(Uuid::new_v4()).context("temporary")?;
    row.retained.push(previous);
    batch
        .journal
        .as_ref()
        .context("journal")?
        .record(0, row)
        .await?;
    drop(batch);
    let (restored, rejected) = restore(fixture.recovery).await?;
    assert!(restored.is_empty());
    assert_eq!(rejected, 1);
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pause_after_recording_intent_but_before_mkdir_remains_resumable() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
    command.current_dir(&fixture.target);
    let destination = Endpoint::connect(command, "target:1".into(), "server".into()).await?;
    let plan = Plan::scan(
        &fixture.local,
        vec![current(&fixture.local, &fixture.source).await?],
        &destination,
        fixture.target.clone(),
        Options::default(),
        &Control::default(),
    )
    .await?;
    let journal = fixture.recovery.join(format!("{}.jsonl", plan.id));
    let mut batch = Batch::new(Arc::new(plan));
    let control = Control::default();
    {
        let mut task = std::pin::pin!(batch.run(
            &fixture.local,
            &destination,
            Some(&fixture.recovery),
            &control
        ));
        let pause = async {
            while !fs::read_to_string(&journal).is_ok_and(|data| data.contains("\"Check\"")) {
                tokio::task::yield_now().await;
            }
            control.pause();
        };
        tokio::select! {
            biased;
            _ = pause => task.await?,
            result = &mut task => { result?; bail!("unexpected completion"); }
        }
    }
    assert!(!fixture.target.join("input").exists());
    drop(batch);
    let mut batch = fixture.recover().await?;
    assert_eq!(
        batch.results.first().context("row")?.outcome,
        Outcome::Pending
    );
    batch
        .run(
            &fixture.local,
            &destination,
            Some(&fixture.recovery),
            &Control::default(),
        )
        .await?;
    assert!(fixture.target.join("input").is_dir());
    destination.close();
    Ok(())
}

#[tokio::test]
async fn compare_sequential_and_windowed_reads_at_fixed_latency() -> Result<()> {
    use std::cell::Cell;
    const BLOCKS: usize = 64;
    const DELAY: Duration = Duration::from_millis(10);
    let control = Control::default();
    let payload: Vec<_> = (0..BLOCKS * BLOCK)
        .map(|index| (index % 251) as u8)
        .collect();
    for local in [true, false] {
        let active = Cell::new(0);
        let peak = Cell::new(0);
        let read = |offset: u64, length: usize| {
            let (active, peak, payload) = (&active, &peak, &payload);
            async move {
                active.set(active.get() + 1);
                peak.set(peak.get().max(active.get()));
                tokio::time::sleep(DELAY).await;
                active.set(active.get() - 1);
                let start = offset as usize;
                Ok(payload
                    .get(start..start + length)
                    .context("read range")?
                    .to_vec())
            }
        };
        let started = Instant::now();
        let mut stream = std::pin::pin!(ordered_blocks(
            0,
            payload.len() as u64,
            local,
            &control,
            read
        ));
        let mut bytes = Vec::with_capacity(payload.len());
        while let Some(block) = stream.next().await {
            bytes.extend(block?);
        }
        let elapsed = started.elapsed();
        assert_eq!(bytes.len(), payload.len());
        assert!(bytes == payload);
        assert_eq!(active.get(), 0);
        assert_eq!(peak.get(), if local { 1 } else { READ_WINDOW });
        eprintln!(
            "mode={} requests={BLOCKS} block_bytes={BLOCK} simulated_latency={DELAY:?} peak={} bytes={} sha256={} elapsed={elapsed:?}",
            if local { "sequential" } else { "windowed" },
            peak.get(),
            bytes.len(),
            hex::encode(Sha256::digest(&bytes)),
        );
    }
    Ok(())
}

#[tokio::test]
async fn preflight_checks_shared_privacy_policy_on_both_sides() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("report.txt"), b"fixture")?;
    fs::write(fixture.source.join("auth.json"), b"fixture")?;
    let plan = fixture.contents(Conflict::Skip).await?;
    let auth = plan
        .plan
        .items
        .iter()
        .find(|item| item.source.path.ends_with("auth.json"))
        .context("auth entry")?;
    assert_eq!(auth.skip, Some(Skip::Sensitive));

    let private_folder = fixture.target.join(".kube");
    fs::create_dir(&private_folder)?;
    let plan = Plan::scan(
        &fixture.local,
        vec![current(&fixture.local, &fixture.source.join("report.txt")).await?],
        &fixture.local,
        private_folder,
        Options::default(),
        &Control::default(),
    )
    .await?;
    assert_eq!(
        plan.items.first().context("report")?.skip,
        Some(Skip::Sensitive)
    );
    assert_eq!(plan.bytes, 0);
    Ok(())
}

#[tokio::test]
async fn a_different_source_with_the_preview_timestamp_requires_new_review() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture.source.join("notes");
    let target = fixture.target.join("notes");
    fs::write(&source, b"new")?;
    fs::write(&target, b"old")?;
    let timestamp = fs::metadata(&source)?.modified()?;
    let mut batch = fixture
        .plan(Options {
            conflict: Conflict::Replace,
            contents_only: true,
            compare: true,
            ..Options::default()
        })
        .await?;
    fs::write(&source, b"bad")?;
    fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(timestamp)?;
    fixture.run(&mut batch).await?;
    assert_eq!(fs::read(&target)?, b"old");
    assert_eq!(
        batch.results.first().context("result")?.outcome,
        Outcome::Failed
    );
    Ok(())
}

#[tokio::test]
async fn selected_differences_preserve_ancestors_exclusions_and_recovery() -> Result<()> {
    let fixture = Fixture::new()?;
    for folder in [&fixture.source, &fixture.target] {
        fs::create_dir_all(folder.join("nested"))?;
        fs::write(folder.join("same"), b"same")?;
    }
    fs::write(fixture.source.join("nested/one"), b"one")?;
    fs::write(fixture.source.join("nested/two"), b"two")?;
    fs::write(fixture.source.join("auth.json"), b"private")?;
    fs::write(fixture.target.join("destination-only"), b"keep")?;
    let options = Options {
        conflict: Conflict::Replace,
        compare: true,
        contents_only: true,
        ..Default::default()
    };
    let mut batch = fixture.plan(options).await?;
    let index = |path: &str| {
        batch
            .plan
            .items
            .iter()
            .position(|item| item.source.path == fixture.source.join(path))
            .context("item")
    };
    let folder = index("nested")?;
    let one = index("nested/one")?;
    let two = index("nested/two")?;
    let same = index("same")?;
    let private = index("auth.json")?;
    let mut selection = Selection::new(&batch.plan);
    selection.differences(&batch.plan)?;
    assert!(selection.includes(one) && selection.includes(two) && selection.includes(folder));
    assert!(!selection.includes(same));
    assert!(selection.set(&batch.plan, private, true).is_err());
    selection.set(&batch.plan, folder, false)?;
    assert!(!selection.includes(one) && !selection.includes(two));
    selection.set(&batch.plan, two, true)?;
    assert!(selection.includes(folder) && selection.includes(two) && !selection.includes(one));
    let mut other = fixture.plan(options).await?;
    assert!(other.restrict(&selection).is_err());
    batch.restrict(&selection)?;
    assert_eq!(batch.plan.bytes, 3);
    fixture.run(&mut batch).await?;
    assert!(batch.restrict(&selection).is_err());
    drop(batch);
    let mut restored = fixture.recover().await?;
    assert_eq!(
        restored.results.get(one).context("one")?.outcome,
        Outcome::Skipped(Skip::Excluded)
    );
    fixture.run(&mut restored).await?;
    assert!(!fixture.target.join("nested/one").exists());
    assert_eq!(fs::read(fixture.target.join("nested/two"))?, b"two");
    assert_eq!(fs::read(fixture.target.join("destination-only"))?, b"keep");
    Ok(())
}

#[tokio::test]
async fn retry_failed_does_not_start_pending_or_unknown_items() -> Result<()> {
    let fixture = Fixture::new()?;
    for name in ["failed", "unknown", "pending"] {
        fs::write(fixture.source.join(name), name)?;
    }
    let mut batch = fixture.contents(Conflict::Skip).await?;
    for (item, result) in batch.plan.items.iter().zip(&mut batch.results) {
        if item.target.ends_with("failed") {
            result.outcome = Outcome::Failed;
        } else if item.target.ends_with("unknown") {
            result.outcome = Outcome::Check;
        }
    }
    batch
        .retry_failed(&fixture.local, &fixture.local, None, &Control::default())
        .await?;
    assert!(fixture.target.join("failed").is_file());
    assert!(!fixture.target.join("pending").exists());
    assert!(!fixture.target.join("unknown").exists());
    Ok(())
}
