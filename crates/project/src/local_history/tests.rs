use super::*;
use crate::trusted_worktrees::{self, PathTrust};
use gpui::{BorrowAppContext as _, TestAppContext};
use std::fs;

fn setup(cx: &mut TestAppContext) -> (tempfile::TempDir, PathBuf) {
    cx.executor().allow_parking();
    let temporary = tempfile::tempdir().expect("isolated history directory");
    let parent = temporary.path().canonicalize().expect("temporary path");
    let root = parent.join("workspace");
    fs::create_dir_all(root.join("src")).expect("project root");
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        trusted_worktrees::init(Default::default(), cx);
        cx.default_global::<Watches>().data = Some(parent.join("profile"));
    });
    (temporary, root)
}

async fn open(root: &Path, cx: &mut TestAppContext) -> (Entity<Project>, WorktreeId) {
    let project =
        Project::test_with_worktree_trust(::fs::RealFs::new(None, cx.executor()), [root], cx).await;
    let (tree, store, trust) = project.read_with(cx, |project, cx| {
        (
            project.worktrees(cx).next().expect("tree").read(cx).id(),
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust store"),
        )
    });
    trust.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    (project, tree)
}

async fn buffer(project: &Entity<Project>, file: &Path, cx: &mut TestAppContext) -> Entity<Buffer> {
    project
        .update(cx, |project, cx| {
            let path = project.find_project_path(file, cx).expect("source path");
            project.open_buffer(path, cx)
        })
        .await
        .expect("open test file")
}

fn saved(path: &Path, before: &str, after: &str) -> HistoryChange {
    HistoryChange {
        old_path: Some(path.to_owned()),
        new_path: Some(path.to_owned()),
        before: before.to_owned(),
        after: after.to_owned(),
    }
}

#[gpui::test]
async fn restart_selective_buffer_restore_is_undoable_and_never_saves(cx: &mut TestAppContext) {
    let (_temp, root) = setup(cx);
    let paths = [root.join("src/One.txt"), root.join("src/Two.txt")];
    for file in &paths {
        fs::write(file, "disk").expect("create input");
    }
    let id = {
        let (project, _) = open(&root, cx).await;
        let mut snapshots = Vec::new();
        for file in &paths {
            let handle = buffer(&project, file, cx).await;
            let before = handle.update(cx, |buffer, cx| {
                buffer.set_text("unsaved original", cx);
                let before = buffer.text_snapshot();
                buffer.set_text("edited", cx);
                before
            });
            snapshots.push((handle, before));
        }
        let id = project
            .update(cx, |project, cx| {
                project.record_buffer_history(HistorySource::Replace, snapshots, cx)
            })
            .await
            .expect("record one batch");
        id
    };
    cx.run_until_parked();
    let (project, tree) = open(&root, cx).await;
    let entries = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("history");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries.first().expect("entry").file_count, 2);
    let stale = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, id.clone(), cx)
        })
        .await
        .expect("preview missing working copies");
    assert_eq!(stale.conflicts, [0, 1]);
    assert!(
        project
            .update(cx, |project, cx| project.restore_local_history(
                stale,
                vec![0],
                cx
            ))
            .await
            .is_err()
    );

    // Recreate the unsaved working copies that a restored editor session supplies.
    let [one, two] = paths;
    let first = buffer(&project, &one, cx).await;
    let second = buffer(&project, &two, cx).await;
    for buffer in [&first, &second] {
        buffer.update(cx, |buffer, cx| buffer.set_text("edited", cx));
    }
    let operation = project
        .update(cx, |project, cx| project.read_local_history(tree, id, cx))
        .await
        .expect("preview restored working copies");
    assert!(operation.conflicts.is_empty());
    second.update(cx, |buffer, cx| buffer.set_text("newest", cx));
    assert!(
        project
            .update(cx, |project, cx| project.restore_local_history(
                operation.clone(),
                vec![1],
                cx
            ))
            .await
            .is_err()
    );
    let transaction = project
        .update(cx, |project, cx| {
            project.restore_local_history(operation.clone(), vec![0], cx)
        })
        .await
        .expect("restore only first file");
    assert_eq!(transaction.0.len(), 1);
    assert_eq!(
        first.read_with(cx, |buffer, _| buffer.text()),
        "unsaved original"
    );
    assert_eq!(second.read_with(cx, |buffer, _| buffer.text()), "newest");
    assert!(first.read_with(cx, |buffer, _| buffer.is_dirty()));
    assert_eq!(fs::read_to_string(&one).expect("saved first"), "disk");
    assert_eq!(fs::read_to_string(&two).expect("saved second"), "disk");
    assert!(first.update(cx, |buffer, cx| buffer.undo(cx)).is_some());
    assert_eq!(first.read_with(cx, |buffer, _| buffer.text()), "edited");
    assert!(!project.update(cx, |project, cx| {
        project.local_history_current(&operation, cx)
    }));
}

#[gpui::test]
async fn private_settings_revoke_entire_group_and_cancel_old_confirmations(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let one = root.join("src/One.java");
    let two = root.join("src/Two.java");
    for path in [&one, &two] {
        fs::write(path, "after\r\n").expect("source");
    }
    let (project, tree) = open(&root, cx).await;
    let changes = [&one, &two]
        .map(|path| saved(path, "before\r\n", "after\r\n"))
        .to_vec();
    let id = project
        .update(cx, |project, cx| {
            project.record_local_history(tree, HistorySource::Java, changes, cx)
        })
        .await
        .expect("saved edits");
    let operation = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, id.clone(), cx)
        })
        .await
        .expect("preview");
    assert_eq!(
        operation.changes.first().expect("change").after,
        "after\r\n"
    );
    assert!(
        project
            .update(cx, |project, cx| project.check_local_history(
                &operation,
                vec![0],
                cx
            ))
            .await
            .is_err()
    );
    project
        .update(cx, |project, cx| {
            project.check_local_history(&operation, vec![0, 1], cx)
        })
        .await
        .expect("whole Java operation");
    let (store, trust) = project.read_with(cx, |project, cx| {
        (
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
        )
    });
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    cx.run_until_parked();
    assert!(
        project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .is_err()
    );
    trust.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    cx.run_until_parked();
    assert!(!project.update(cx, |project, cx| {
        project.local_history_current(&operation, cx)
    }));
    let fresh = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, id.clone(), cx)
        })
        .await
        .expect("new review");
    let configure = |text, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(
                            RelPath::from_unix_str("src").expect("directory").into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        text,
                        cx,
                    )
                    .expect("valid directory settings");
            });
        });
        cx.run_until_parked();
    };
    configure(Some(r#"{"private_files":["**/Two.java"]}"#), cx);
    assert!(!project.update(cx, |project, cx| project.local_history_current(&fresh, cx)));
    assert!(
        project
            .update(cx, |project, cx| project.read_local_history(
                tree,
                id.clone(),
                cx
            ))
            .await
            .is_err()
    );
    configure(None, cx);
    assert!(
        project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("pruned history")
            .is_empty()
    );
}

#[gpui::test]
async fn history_rejects_secrets_nested_trees_and_unsafe_paths(cx: &mut TestAppContext) {
    let (_temp, root) = setup(cx);
    let path = root.join("src/File.java");
    fs::write(&path, "after").expect("target");
    fs::write(root.join(".gitignore"), "ignored.java\n").expect("ignore");
    fs::write(root.join("ignored.java"), "after").expect("ignored");
    let (project, tree) = open(&root, cx).await;
    for change in [
        saved(&path, "password = \"sample\"", "after"),
        saved(&path, &"x".repeat(storage::FILE_LIMIT + 1), "after"),
        saved(&root.join("ignored.java"), "before", "after"),
        saved(&root.join("src/../src/File.java"), "before", "after"),
        saved(&root.join("target/generated/File.java"), "before", "after"),
        saved(&root.join(".hidden"), "before", "after"),
    ] {
        assert!(
            project
                .update(cx, |project, cx| project.record_local_history(
                    tree,
                    HistorySource::Java,
                    vec![change],
                    cx
                ))
                .await
                .is_err()
        );
    }
    let nested = project
        .update(cx, |project, cx| {
            project.create_worktree(root.join("src"), true, cx)
        })
        .await
        .expect("nested worktree");
    let change = saved(&path, "before", "after");
    assert!(
        project
            .update(cx, |project, cx| project.record_local_history(
                tree,
                HistorySource::Java,
                vec![change],
                cx
            ))
            .await
            .is_err()
    );
    drop(nested);
    assert!(
        project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("history")
            .is_empty()
    );
}

#[gpui::test]
async fn saved_buffer_history_survives_a_real_reopen_without_accepting_replaced_files(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let file = root.join("src/Order.txt");
    fs::write(&file, "before\r\n").expect("input");
    let id = {
        let (project, _) = open(&root, cx).await;
        let handle = buffer(&project, &file, cx).await;
        let before = handle.update(cx, |buffer, cx| {
            let before = buffer.text_snapshot();
            buffer.set_text("after\n", cx);
            before
        });
        let id = project
            .update(cx, |project, cx| {
                project.record_buffer_history(
                    HistorySource::Agent,
                    vec![(handle.clone(), before)],
                    cx,
                )
            })
            .await
            .expect("record the edit before saving");
        project
            .update(cx, |project, cx| project.save_buffer(handle, cx))
            .await
            .expect("save");
        id
    };
    cx.run_until_parked();
    let (project, tree) = open(&root, cx).await;
    let preview = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, id.clone(), cx)
        })
        .await
        .expect("preview after reopening");
    assert!(preview.conflicts.is_empty());
    let transaction = project
        .update(cx, |project, cx| {
            project.restore_local_history(preview, vec![0], cx)
        })
        .await
        .expect("restore after reopening");
    let restored = transaction.0.keys().next().expect("restored buffer");
    assert_eq!(
        restored.read_with(cx, |buffer, _| buffer.text()),
        "before\n"
    );
    assert_eq!(
        fs::read_to_string(&file).expect("untouched disk"),
        "after\r\n"
    );
    drop(transaction);
    fs::rename(&file, root.join("retired.txt")).expect("retire old file");
    fs::write(&file, "after\r\n").expect("replacement inode");
    let preview = project
        .update(cx, |project, cx| project.read_local_history(tree, id, cx))
        .await;
    assert!(preview.is_err() || preview.is_ok_and(|preview| !preview.conflicts.is_empty()));
}
