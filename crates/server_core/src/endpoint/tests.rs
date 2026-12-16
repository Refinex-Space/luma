use std::fs;

use tempfile::tempdir;

use super::*;

#[test]
fn handles_can_cross_tasks() {
    fn shared<T: Send + Sync>() {}
    shared::<Endpoint>();
    shared::<FileHandle>();
}

#[cfg(unix)]
#[test]
fn raw_names_are_identity_and_never_change_the_parent() -> Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let root = Path::new("/sandbox");
    for name in ["", ".", "..", "../x", "x/y", "/absolute", "nul\0x"] {
        assert!(sftp::child_path(root, name.into()).is_err());
    }
    let raw = b"name-\xff\n";
    let path = sftp::child_path(root, raw.into())?;
    assert_eq!(path.file_name(), Some(OsStr::from_bytes(raw)));
    let entry = Entry {
        path,
        kind: Kind::File,
        size: 1,
        modified: None,
        mode: None,
        uid: None,
        gid: None,
    };
    let json = serde_json::to_vec(&entry)?;
    assert_eq!(serde_json::from_slice::<Entry>(&json)?, entry);
    Ok(())
}

async fn exercise_files(endpoint: &Endpoint, root: &Path) -> Result<()> {
    let folder = root.join("目录 with spaces");
    endpoint.mkdir(&folder).await?;
    let target = folder.join("notes.txt");
    let temporary = folder.join(".temporary");
    let original = vec![b'a'; BLOCK_SIZE * 3 + 29];
    let file = endpoint.open_write(&target, false).await?;
    file.write_at(0, &original).await?;
    file.sync().await?;
    file.close().await?;
    assert!(endpoint.open_write(&target, false).await.is_err());
    assert!(endpoint.open_write(&temporary, true).await.is_err());
    assert_eq!(
        read_range(endpoint, &target, 15, original.len()).await?,
        &original[15..]
    );
    assert!(
        read_range(endpoint, &target, original.len() as u64, 10)
            .await?
            .is_empty()
    );
    let file = endpoint.open_write(&target, true).await?;
    file.write_at(0, b"b").await?;
    file.close().await?;
    #[cfg(unix)]
    endpoint.chmod(&target, 0o654).await?;
    let baseline = endpoint.stat(&target).await?.context("missing file")?;
    assert_eq!(baseline.size, original.len() as u64);
    let error = replace_text(endpoint, &baseline, &original, b"wrong")
        .await
        .expect_err("same length, different bytes");
    assert_eq!(error.to_string(), CONFLICT);
    let changed = read_range(endpoint, &target, 0, original.len()).await?;
    assert_eq!(changed.first(), Some(&b'b'));
    let saved = replace_text(endpoint, &baseline, &changed, b"saved").await?;
    assert_eq!(saved.size, 5);
    assert_eq!(saved.mode, baseline.mode);
    endpoint
        .open_write(&temporary, false)
        .await?
        .close()
        .await?;
    assert!(endpoint.rename(&temporary, &target, false).await.is_err());
    assert_eq!(read_range(endpoint, &target, 0, 10).await?, b"saved");
    assert!(endpoint.remove(&folder, true).await.is_err());
    endpoint.remove(&target, false).await?;
    endpoint.rename(&temporary, &target, false).await?;
    assert_eq!(endpoint.list(&folder).await?.len(), 1);
    endpoint.remove(&target, false).await?;
    endpoint.remove(&folder, true).await?;
    assert_eq!(endpoint.stat(&target).await?, None);
    Ok(())
}

#[tokio::test]
async fn local_files_commit_and_detect_conflicts() -> Result<()> {
    let root = tempdir()?;
    let endpoint = Endpoint::local();
    exercise_files(&endpoint, root.path()).await?;
    assert!(endpoint.available_space(root.path()).await?.is_some());
    Ok(())
}

#[cfg(unix)]
async fn exercise_symlinks(endpoint: &Endpoint, root: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    let outside = root.join("outside");
    let folder = root.join("folder");
    let link = root.join("link");
    let data = outside.join("source");
    let temporary = root.join("temporary");
    fs::create_dir(&outside)?;
    fs::create_dir(&folder)?;
    fs::write(&data, b"outside")?;
    fs::write(&temporary, b"staged")?;
    symlink(&data, &link)?;
    assert_eq!(endpoint.read_link(&link).await?, data);
    assert_eq!(
        endpoint.stat(&link).await?.context("missing link")?.kind,
        Kind::Symlink
    );
    assert!(endpoint.open_read(&link).await.is_err());
    assert!(endpoint.open_write(&link, true).await.is_err());
    assert!(endpoint.chmod(&link, 0o777).await.is_err());
    assert!(endpoint.rename(&temporary, &link, true).await.is_err());
    assert!(endpoint.stat(&folder).await?.is_some());
    fs::remove_dir(&folder)?;
    symlink(&outside, &folder)?;
    assert!(endpoint.list(&folder).await.is_err());
    let with_separator = folder.join("");
    assert!(endpoint.list(&with_separator).await.is_err());
    assert!(endpoint.stat(&folder.join("source")).await.is_err());
    assert!(
        endpoint
            .open_write(&folder.join("new"), false)
            .await
            .is_err()
    );
    assert!(
        endpoint
            .remove(&folder.join("source"), false)
            .await
            .is_err()
    );
    assert!(
        endpoint
            .rename(&temporary, &folder.join("source"), true)
            .await
            .is_err()
    );
    assert!(
        endpoint
            .rename(&temporary, &folder.join("new"), false)
            .await
            .is_err()
    );
    assert!(
        endpoint
            .open_write(&root.join("outside/../escape"), false)
            .await
            .is_err()
    );
    endpoint.remove(&link, false).await?;
    assert_eq!(fs::read(data)?, b"outside");
    assert_eq!(fs::read_dir(outside)?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn local_no_follow_and_single_link_resume() -> Result<()> {
    let root = tempdir()?;
    let endpoint = Endpoint::local();
    exercise_symlinks(&endpoint, root.path()).await?;
    let path = root.path().join("file");
    fs::write(&path, b"data")?;
    endpoint.chmod(&path, 0o640).await?;
    assert_eq!(
        endpoint.stat(&path).await?.and_then(|file| file.mode),
        Some(0o640)
    );
    fs::hard_link(&path, root.path().join("hardlink"))?;
    assert!(endpoint.open_write(&path, true).await.is_err());
    Ok(())
}

async fn exercise_batches(endpoint: &Endpoint, root: &Path) -> Result<()> {
    let folder = root.join("many");
    fs::create_dir(&folder)?;
    let count = if std::env::var_os("LUMA_TEST_LARGE_DIRECTORY").is_some() {
        100_000
    } else {
        384
    };
    for index in 0..count {
        fs::write(folder.join(index.to_string()), b"")?;
    }
    let mut first = 0;
    let started = std::time::Instant::now();
    endpoint
        .list_batches(&folder, |entries| {
            assert_eq!(first, 0);
            first = entries.len();
            if count == 100_000 {
                eprintln!("First {first}/{count} entries in {:?}", started.elapsed());
            }
            false
        })
        .await?;
    assert!((1..384).contains(&first));
    assert_eq!(endpoint.list(&folder).await?.len(), count);
    Ok(())
}

#[tokio::test]
async fn local_listing_stops_after_first_batch() -> Result<()> {
    let root = tempdir()?;
    exercise_batches(&Endpoint::local(), root.path()).await
}

#[cfg(target_os = "macos")]
async fn subsystem(root: &Path, args: &[&str]) -> Result<Endpoint> {
    let mut command = Command::new("/usr/libexec/sftp-server");
    command.args(args).current_dir(root);
    Endpoint::connect(command, "temporary".into(), "Test".into()).await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_sftp_subsystem_files_links_and_shutdown() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let endpoint = subsystem(&root, &[]).await?;
    assert_eq!(endpoint.home(), root);
    assert!(endpoint.active());
    exercise_files(&endpoint, &root).await?;
    exercise_batches(&endpoint, &root).await?;
    exercise_symlinks(&endpoint, &root).await?;
    let sparse = root.join("sparse");
    let offset = (1_u64 << 32) + 123;
    let handle = endpoint.open_write(&sparse, false).await?;
    handle.write_at(offset, b"tail").await?;
    handle.close().await?;
    assert_eq!(read_range(&endpoint, &sparse, offset, 32).await?, b"tail");
    assert_eq!(
        read_range(&Endpoint::local(), &sparse, offset, 32).await?,
        b"tail"
    );
    let special = root.join("中文\n'$(echo) *??");
    fs::write(&special, b"data")?;
    assert!(
        endpoint
            .list(&root)
            .await?
            .iter()
            .any(|entry| entry.path == special)
    );
    endpoint.chmod(&special, 0o640).await?;
    assert_eq!(
        endpoint.stat(&special).await?.and_then(|file| file.mode),
        Some(0o640)
    );
    assert!(endpoint.available_space(&root).await?.is_some());
    let file = endpoint.open_read(&special).await?;
    let clone = endpoint.clone();
    endpoint.close();
    assert!(!clone.active());
    assert!(clone.stat(&special).await.is_err());
    assert!(file.read_at(0, 1).await.is_err());
    assert!(clone.remove(&special, false).await.is_err());
    assert_eq!(fs::read(special)?, b"data");
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_sftp_readonly_and_disabled_rename_keep_original() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let file = root.join("original");
    fs::write(&file, b"original")?;
    let readonly = subsystem(&root, &["-R"]).await?;
    assert_eq!(readonly.list(&root).await?.len(), 1);
    let error = readonly
        .mkdir(&root.join("denied"))
        .await
        .expect_err("read-only");
    assert_eq!(error.to_string(), "Permission denied.");
    assert!(readonly.active());
    readonly.close();
    let endpoint = subsystem(&root, &["-P", "posix-rename"]).await?;
    endpoint.chmod(&file, 0o654).await?;
    let expected = endpoint.stat(&file).await?.context("missing original")?;
    let error = replace_text(&endpoint, &expected, b"original", b"changed")
        .await
        .expect_err("rename denied");
    assert_eq!(fs::read(&file)?, b"original");
    assert_eq!(endpoint.stat(&file).await?, Some(expected));
    assert_eq!(error.to_string(), UNSUPPORTED_REPLACE);
    assert_eq!(endpoint.list(&root).await?.len(), 1);
    endpoint.close();
    Ok(())
}

#[cfg(unix)]
async fn late_conflict(endpoint: &Endpoint, root: &Path) -> Result<anyhow::Error> {
    let file = root.join("original");
    fs::write(&file, b"original")?;
    endpoint.chmod(&file, 0o654).await?;
    let expected = endpoint.stat(&file).await?.context("missing original")?;
    let mut save = std::pin::pin!(replace_text(endpoint, &expected, b"original", b"changed"));
    let mut changed = false;
    let error = std::future::poll_fn(|context| {
        let result = save.as_mut().poll(context);
        if !changed && fs::read_dir(root)?.count() > 1 {
            fs::write(&file, b"external")?;
            changed = true;
        }
        result
    })
    .await
    .expect_err("late conflict");
    assert!(changed);
    assert_eq!(fs::read(&file)?, b"external");
    Ok(error)
}

#[cfg(unix)]
#[tokio::test]
async fn local_late_conflict_removes_only_the_exclusive_draft() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let error = late_conflict(&Endpoint::local(), &root).await?;
    assert_eq!(error.to_string(), CONFLICT);
    assert_eq!(fs::read_dir(root)?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn local_draft_check_rejects_identical_replacements_and_links() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let path = root.join(".luma-edit-test.tmp");
    let other = root.join("other");
    let endpoint = Endpoint::local();
    let writer = endpoint.open_write(&path, false).await?;
    writer.write_at(0, b"draft").await?;
    fs::hard_link(&path, &other)?;
    assert!(check_local_draft(&writer, &path, true).await.is_err());
    assert_eq!(fs::read(&path)?, b"draft");
    fs::remove_file(&path)?;
    let replacement = endpoint.open_write(&path, false).await?;
    replacement.write_at(0, b"draft").await?;
    replacement.close().await?;
    assert!(check_local_draft(&writer, &path, false).await.is_err());
    assert!(check_local_draft(&writer, &path, true).await.is_err());
    assert_eq!(fs::read(&path)?, b"draft");
    assert_eq!(fs::read(&other)?, b"draft");
    writer.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_sftp_missing_handle_permissions_preserves_original() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let file = root.join("original");
    fs::write(&file, b"original")?;
    let endpoint = subsystem(&root, &["-P", "fsetstat"]).await?;
    endpoint.chmod(&file, 0o654).await?;
    let expected = endpoint.stat(&file).await?.context("missing original")?;
    let error = replace_text(&endpoint, &expected, b"original", b"changed")
        .await
        .expect_err("cannot preserve permissions");
    assert_eq!(fs::read(&file)?, b"original");
    assert_eq!(endpoint.stat(&file).await?, Some(expected));
    let path = &error
        .downcast_ref::<UnconfirmedDraft>()
        .context("missing temporary file warning")?
        .0;
    assert_eq!(fs::metadata(path)?.len(), 0);
    assert_eq!(
        endpoint.stat(path).await?.and_then(|draft| draft.mode),
        Some(0o600)
    );
    endpoint.close();
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_sftp_checks_published_bytes_before_sharing_permissions() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let file = root.join("original");
    fs::write(&file, b"original")?;
    let endpoint = subsystem(&root, &[]).await?;
    endpoint.chmod(&file, 0o654).await?;
    let expected = endpoint.stat(&file).await?.context("missing original")?;
    let mut save = std::pin::pin!(replace_text(&endpoint, &expected, b"original", b"changed"));
    let mut changed = false;
    let error = std::future::poll_fn(|context| {
        let result = save.as_mut().poll(context);
        if !changed && fs::read(&file)? == b"changed" {
            fs::write(&file, b"tampered")?;
            changed = true;
        }
        result
    })
    .await
    .expect_err("content changed after rename");
    assert!(changed);
    assert_eq!(error.to_string(), UNKNOWN_RESULT);
    assert_eq!(fs::read(&file)?, b"tampered");
    assert_eq!(
        endpoint.stat(&file).await?.and_then(|entry| entry.mode),
        Some(0o600)
    );
    endpoint.close();
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_sftp_late_conflict_keeps_the_draft_private() -> Result<()> {
    let temporary = tempdir()?;
    let root = temporary.path().canonicalize()?;
    let file = root.join("original");
    let endpoint = subsystem(&root, &[]).await?;
    let error = late_conflict(&endpoint, &root).await?;
    let draft = endpoint
        .list(&root)
        .await?
        .into_iter()
        .find(|entry| entry.path != file)
        .context("missing draft")?;
    assert_eq!(draft.mode, Some(0o600));
    assert!(crate::policy::is_staging_path(&draft.path));
    assert!(crate::policy::private_path(&draft.path));
    assert!(error.to_string().contains("temporary file"));
    endpoint.close();
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn ssh_stderr_is_drained_and_never_returned_verbatim() -> Result<()> {
    let root = tempdir()?;
    let error = subsystem(root.path(), &["-Q", "sensitive-test-value"])
        .await
        .err()
        .context("expected invalid query")?;
    assert!(!format!("{error:?}").contains("sensitive-test-value"));
    Ok(())
}
