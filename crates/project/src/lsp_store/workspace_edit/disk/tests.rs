use super::*;
use fs::{FakeFs, RealFs};
use futures::TryStreamExt as _;
use gpui::BackgroundExecutor;
use std::collections::BTreeSet;

async fn entries(fs: &dyn Fs, path: &Path) -> Result<BTreeSet<PathBuf>> {
    fs.read_dir(path).await?.try_collect().await
}

async fn exercise_recovery(fs: Arc<dyn Fs>, root: &Path) -> Result<()> {
    let source = root.join("one.txt");
    let destination = root.join("two.txt");
    let folder = root.join("folder");
    let nested = folder.join("nested.bin");
    let moved = root.join("moved");
    let created = root.join("new");
    let created_file = created.join("test");
    let occupied = root.join("occupied");
    let original = "磁盘\r\n".as_bytes();
    let binary = b"\0\xff\x81\r\n";
    fs.write(&source, original).await?;
    fs.write(&destination, b"previous target").await?;
    fs.write(&nested, binary).await?;
    let mut journal = Journal::new(fs.clone(), vec![root.to_owned()]);
    for path in [
        &source,
        &destination,
        &folder,
        &nested,
        &moved,
        &created,
        &created_file,
        &occupied,
    ] {
        journal.observe(path).await?;
    }
    assert!(!journal.is_empty_directory(&folder));
    assert!(journal.matches_original(&nested, binary));
    assert!(!journal.matches_original(&nested, b"\0\xff\x80\r\n"));
    assert!(!journal.matches_original(&created, b""));
    journal.verify().await?;
    journal.write(&source, b"saved\r\n".to_vec()).await?;
    journal.rename(&source, &destination, true).await?;
    assert_eq!(fs.load_bytes(&destination).await?, b"saved\r\n");
    assert_eq!(journal.observe(&source).await?, Kind::File);
    assert!(journal.matches_original(&source, original));
    assert!(!journal.matches_original(&source, b"saved\r\n"));
    journal.rename(&folder, &moved, false).await?;
    assert_eq!(fs.load_bytes(&moved.join("nested.bin")).await?, binary);
    journal.create(&created, true, false).await?;
    journal.create(&created_file, false, false).await?;
    journal.write(&created_file, b"new".to_vec()).await?;
    journal.delete(&moved, true).await?;
    journal.verify().await?;
    fs.write(&occupied, b"external").await?;
    assert!(
        journal
            .rename(&created_file, &occupied, true)
            .await
            .is_err()
    );
    journal.rollback().await?;
    assert_eq!(fs.load_bytes(&source).await?, original);
    assert_eq!(fs.load_bytes(&destination).await?, b"previous target");
    assert_eq!(fs.load_bytes(&nested).await?, binary);
    assert_eq!(fs.load_bytes(&occupied).await?, b"external");
    assert_eq!(
        entries(fs.as_ref(), root).await?,
        BTreeSet::from([source, destination, occupied, folder])
    );
    Ok(())
}

#[gpui::test]
async fn workspace_edit_failure_restores_fake_disk(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    fs.pause_events();
    exercise_recovery(fs, Path::new(util::path!("/project")))
        .await
        .expect("restore without watcher events");
}

#[gpui::test]
async fn workspace_edit_failure_restores_real_disk(executor: BackgroundExecutor) {
    executor.allow_parking();
    let temp = tempfile::tempdir().expect("isolated workspace");
    let root = temp.path().canonicalize().expect("canonical workspace");
    exercise_recovery(RealFs::new(None, executor), &root)
        .await
        .expect("restore original bytes and names");
}

#[gpui::test]
async fn workspace_edit_directory_changes_do_not_remove_foreign_entries(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let folder = root.join("folder");
    let file = folder.join("file");
    let new = root.join("new");
    fs.write(&file, b"before").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&folder).await.expect("directory");
    journal.observe(&new).await.expect("destination");
    assert!(journal.delete(&folder, false).await.is_err());
    journal.rename(&folder, &new, false).await.expect("move");
    let external = new.join("external");
    fs.write(&external, b"third party")
        .await
        .expect("concurrent write");
    assert!(journal.verify().await.is_err());
    assert!(journal.rollback().await.is_err());
    assert_eq!(
        fs.load_bytes(&external).await.expect("external file"),
        b"third party"
    );
    assert_eq!(
        fs.load_bytes(&new.join("file"))
            .await
            .expect("original file"),
        b"before"
    );
}

#[gpui::test]
async fn workspace_edit_keeps_changed_target_and_original_backup(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let path = root.join("target");
    fs.write(&path, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&path).await.expect("input");
    journal.create(&path, false, true).await.expect("replace");
    fs.write(&path, b"other").await.expect("concurrent write");
    let error = journal.rollback().await.expect_err("manual recovery");
    assert_eq!(
        fs.load_bytes(&path).await.expect("external bytes"),
        b"other"
    );
    let mut remaining = entries(fs.as_ref(), root).await.expect("list files");
    remaining.remove(&path);
    assert_eq!(remaining.len(), 1);
    let backup = remaining.first().expect("recovery copy");
    assert!(error.to_string().contains(&backup.display().to_string()));
    assert_eq!(
        fs.load_bytes(backup).await.expect("original backup"),
        b"original"
    );
}

#[gpui::test]
async fn workspace_edit_never_discards_published_bytes_if_backup_changed(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let path = root.join("file");
    fs.write(&path, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&path).await.expect("file");
    journal
        .write(&path, b"published".to_vec())
        .await
        .expect("save");
    let mut remaining = entries(fs.as_ref(), root).await.expect("list files");
    remaining.remove(&path);
    let backup = remaining.first().expect("backup");
    fs.write(backup, b"external")
        .await
        .expect("concurrent write");
    assert!(journal.verify().await.is_err());
    assert!(journal.rollback().await.is_err());
    assert_eq!(
        fs.load_bytes(&path).await.expect("published bytes"),
        b"published"
    );
    assert_eq!(
        fs.load_bytes(backup).await.expect("external bytes"),
        b"external"
    );
}

#[gpui::test]
async fn workspace_edit_committed_move_cleans_nested_backups(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let folder = root.join("folder");
    let nested = folder.join("child");
    let moved = root.join("new");
    fs.write(&nested, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.set_path_filter(|path| !path.to_string_lossy().contains(".luma-workspace-edit-"));
    journal.observe(&folder).await.expect("directory");
    journal.observe(&nested).await.expect("nested file");
    journal.observe(&moved).await.expect("new folder");
    journal
        .write(&nested, b"published".to_vec())
        .await
        .expect("save");
    journal.rename(&folder, &moved, false).await.expect("move");
    journal.verify().await.expect("verify move");
    journal.finish().await.expect("cleanup");
    assert_eq!(
        entries(fs.as_ref(), root).await.expect("root"),
        BTreeSet::from([moved.clone()])
    );
    let child = moved.join("child");
    assert_eq!(
        fs.load_bytes(&child).await.expect("published bytes"),
        b"published"
    );
    assert_eq!(
        entries(fs.as_ref(), &moved).await.expect("directory"),
        BTreeSet::from([child])
    );
}

#[cfg(unix)]
#[gpui::test]
async fn workspace_edit_real_permissions_and_link_protection(executor: BackgroundExecutor) {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    executor.allow_parking();
    let fs = RealFs::new(None, executor);
    let temp = tempfile::tempdir().expect("isolated workspace");
    let root = temp.path().canonicalize().expect("canonical root");
    let path = root.join("private");
    let link = root.join("alias");
    let readonly = root.join("readonly");
    std::fs::write(&path, b"old").expect("seed");
    std::fs::write(&readonly, b"protected").expect("seed");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("permissions");
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o444)).expect("read-only");
    symlink(&path, &link).expect("symlink");
    let mut journal = Journal::new(fs.clone(), vec![root.clone()]);
    assert!(journal.observe(&readonly).await.is_err());
    assert!(journal.observe(&link).await.is_err());
    assert!(journal.observe(&root.join("../outside")).await.is_err());
    journal.observe(&path).await.expect("observe source");
    journal.write(&path, b"new".to_vec()).await.expect("save");
    assert_eq!(
        path.metadata().expect("new file").permissions().mode() & 0o777,
        0o640
    );
    journal.finish().await.expect("cleanup");
    assert_eq!(std::fs::read(&path).expect("new bytes"), b"new");
    assert_eq!(
        entries(fs.as_ref(), &root).await.expect("files"),
        BTreeSet::from([path, link, readonly])
    );
}

#[gpui::test]
async fn workspace_edit_damaged_directory_backup_preserves_nested_recovery_material(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let folder = root.join("folder");
    let child = folder.join("child");
    fs.write(&child, b"old").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&folder).await.expect("directory");
    journal.delete(&child, false).await.expect("remove child");
    journal
        .delete(&folder, false)
        .await
        .expect("remove logically empty folder");
    let directories = entries(fs.as_ref(), root).await.expect("backups");
    let backup = directories.first().expect("directory backup");
    let files = entries(fs.as_ref(), backup).await.expect("backup contents");
    let nested = files.first().expect("nested backup");
    let external = backup.join("foreign");
    fs.write(&external, b"unrelated")
        .await
        .expect("concurrent write");
    let error = journal
        .finish()
        .await
        .expect_err("cannot clean changed directory");
    assert!(error.to_string().contains(&backup.display().to_string()));
    assert_eq!(
        fs.load_bytes(&external).await.expect("foreign file"),
        b"unrelated"
    );
    assert_eq!(
        fs.load_bytes(nested)
            .await
            .expect("preserve original bytes"),
        b"old"
    );
}

#[gpui::test]
async fn workspace_edit_recreated_tree_preserves_old_and_new_paths(executor: BackgroundExecutor) {
    for commit in [false, true] {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(util::path!("/project"));
        let folder = root.join("folder");
        let child = folder.join("file");
        let nested = folder.join("sub");
        let binary = nested.join("data.bin");
        fs.write(&child, b"old").await.expect("seed");
        fs.write(&binary, b"\xff\x00\r\n")
            .await
            .expect("seed binary");
        let mut journal = Journal::new(fs.clone(), vec![root.into()]);
        journal.observe(&folder).await.expect("directory");
        journal.observe(&child).await.expect("file");
        journal
            .delete(&folder, true)
            .await
            .expect("recursive delete");
        journal
            .create(&folder, true, false)
            .await
            .expect("recreate folder");
        journal
            .create(&child, false, false)
            .await
            .expect("recreate file");
        journal
            .write(&child, b"new".to_vec())
            .await
            .expect("save new file");
        journal.verify().await.expect("new tree");
        if commit {
            journal.finish().await.expect("cleanup");
            assert_eq!(fs.load_bytes(&child).await.expect("new bytes"), b"new");
            assert_eq!(
                entries(fs.as_ref(), &folder).await.expect("new folder"),
                BTreeSet::from([child])
            );
        } else {
            journal.rollback().await.expect("restore");
            assert_eq!(fs.load_bytes(&child).await.expect("old bytes"), b"old");
            assert_eq!(
                fs.load_bytes(&binary).await.expect("old binary"),
                b"\xff\x00\r\n"
            );
            assert_eq!(
                entries(fs.as_ref(), &folder).await.expect("old folder"),
                BTreeSet::from([child, nested])
            );
        }
        assert_eq!(
            entries(fs.as_ref(), root).await.expect("root"),
            BTreeSet::from([folder])
        );
    }
}

#[gpui::test]
async fn workspace_edit_rename_conflict_restores_available_source_on_real_disk(
    executor: BackgroundExecutor,
) {
    executor.allow_parking();
    let fs = RealFs::new(None, executor);
    let temp = tempfile::tempdir().expect("isolated workspace");
    let root = temp.path().canonicalize().expect("canonical root");
    let source = root.join("old");
    let destination = root.join("new");
    std::fs::write(&source, b"disk").expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.clone()]);
    journal.observe(&source).await.expect("source");
    journal.observe(&destination).await.expect("destination");
    journal
        .write(&source, b"edited".to_vec())
        .await
        .expect("save");
    journal
        .rename(&source, &destination, false)
        .await
        .expect("rename");
    std::fs::write(&destination, b"concurrent").expect("concurrent write");
    assert!(journal.verify().await.is_err());
    let error = journal
        .rollback()
        .await
        .expect_err("external destination retained");
    assert!(
        error
            .to_string()
            .contains(&destination.display().to_string())
    );
    assert_eq!(std::fs::read(&source).expect("restored original"), b"disk");
    assert_eq!(
        std::fs::read(&destination).expect("retained external version"),
        b"concurrent"
    );
    assert_eq!(
        entries(fs.as_ref(), &root).await.expect("root"),
        BTreeSet::from([source, destination])
    );
}

#[gpui::test]
async fn workspace_edit_replaced_empty_file_keeps_its_new_parent(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    fs.create_dir(root).await.expect("root");
    let parent = root.join("new");
    let path = parent.join("empty");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&parent).await.expect("absent parent");
    journal.observe(&path).await.expect("absent file");
    journal
        .create(&parent, true, false)
        .await
        .expect("create parent");
    journal
        .create(&path, false, false)
        .await
        .expect("create file");
    fs.atomic_write_checked(path.clone(), FileSnapshot::Present(Vec::new()), Vec::new())
        .await
        .expect("replace inode");
    assert!(journal.rollback().await.is_err());
    assert!(fs.is_file(&path).await);
    assert!(fs.is_dir(&parent).await);
}

#[gpui::test]
async fn workspace_edit_validation_does_not_read_new_or_replaced_files(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let new = root.join("absent");
    let existing = root.join("existing");
    fs.write(&existing, b"initial").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&new).await.expect("absent");
    journal.observe(&existing).await.expect("existing");
    let original_loads = fs.load_count_for_path(&existing);
    fs.write(&new, b"other").await.expect("concurrent creation");
    assert!(journal.verify().await.is_err());
    assert_eq!(fs.load_count_for_path(&new), 0);
    fs.remove_file(&new, Default::default())
        .await
        .expect("remove fixture");
    fs.atomic_write_checked(
        existing.clone(),
        FileSnapshot::Present(b"initial".to_vec()),
        b"updated".to_vec(),
    )
    .await
    .expect("replacement");
    assert!(journal.verify().await.is_err());
    assert_eq!(fs.load_count_for_path(&existing), original_loads);
}

#[gpui::test]
async fn workspace_edit_directory_rejects_restricted_descendants_before_reading(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let folder = root.join("folder");
    let restricted = folder.join("nested").join("restricted");
    fs.write(&restricted, b"fixture").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.set_path_filter(|path| !path.ends_with("restricted"));
    assert!(journal.observe(&folder).await.is_err());
    assert!(journal.observe(&restricted).await.is_err());
    assert_eq!(fs.load_count_for_path(&restricted), 0);
    assert!(!journal.matches_original(&restricted, b"fixture"));
    assert!(fs.is_file(&restricted).await);
}

#[gpui::test]
async fn workspace_edit_removed_file_can_become_a_directory(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let parent = root.join("file");
    let child = parent.join("child");
    fs.write(&parent, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&parent).await.expect("file");
    assert_eq!(
        journal.observe(&child).await.expect("child did not exist"),
        Kind::Missing
    );
    journal.verify().await.expect("original file");
    journal
        .delete(&parent, false)
        .await
        .expect("delete old file");
    journal
        .create(&parent, true, false)
        .await
        .expect("create directory");
    journal
        .create(&child, false, false)
        .await
        .expect("create child");
    journal.verify().await.expect("new tree");
    journal.rollback().await.expect("restore old file");
    assert_eq!(
        fs.load_bytes(&parent).await.expect("original file"),
        b"original"
    );
    assert_eq!(
        entries(fs.as_ref(), root).await.expect("root"),
        BTreeSet::from([parent])
    );
}

#[gpui::test]
async fn workspace_edit_rejects_aliases_before_overwrite(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    fs.set_case_sensitive(false);
    let root = Path::new(util::path!("/project"));
    let source = root.join("file.rs");
    let alias = root.join("FILE.rs");
    fs.write(&source, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    assert_eq!(journal.observe(&source).await.expect("source"), Kind::File);
    assert!(journal.observe(&alias).await.is_err());
    assert_eq!(
        entries(fs.as_ref(), root).await.expect("root"),
        BTreeSet::from([source])
    );
}

#[gpui::test]
async fn workspace_edit_preflight_does_not_adopt_new_directory_children(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let folder = root.join("folder");
    let child = folder.join("external");
    fs.create_dir(&folder).await.expect("empty folder");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.observe(&folder).await.expect("directory");
    assert!(journal.is_empty_directory(&folder));
    fs.write(&child, b"new").await.expect("concurrent write");
    assert!(journal.observe(&child).await.is_err());
    assert_eq!(fs.load_count_for_path(&child), 0);
}

#[gpui::test]
async fn workspace_edit_directory_move_checks_each_projected_destination(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    let root = Path::new(util::path!("/project"));
    let source = root.join("source");
    let file = source.join("child");
    let target = root.join("target");
    let restricted = target.join("child");
    fs.write(&file, b"original").await.expect("seed");
    let mut journal = Journal::new(fs.clone(), vec![root.into()]);
    journal.set_path_filter(move |path| path != restricted);
    journal.observe(&source).await.expect("directory");
    journal.observe(&target).await.expect("new path");
    assert!(journal.rename(&source, &target, false).await.is_err());
    assert_eq!(
        entries(fs.as_ref(), root).await.expect("root"),
        BTreeSet::from([source])
    );
    assert_eq!(
        fs.load_bytes(&file).await.expect("source retained"),
        b"original"
    );
}
