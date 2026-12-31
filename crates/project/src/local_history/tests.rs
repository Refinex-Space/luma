use super::*;
use crate::trusted_worktrees::{self, PathTrust};
use gpui::{BorrowAppContext as _, TestAppContext};
use std::fs;

pub(super) fn setup(cx: &mut TestAppContext) -> (tempfile::TempDir, PathBuf) {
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

pub(super) async fn open(root: &Path, cx: &mut TestAppContext) -> (Entity<Project>, WorktreeId) {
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
#[gpui::test]
async fn local_history_consecutive_saves_publish_in_order_and_keep_later_edits(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let file = root.join("src/Order.txt");
    fs::write(&file, "one\r\n").expect("source");
    let (project, _) = open(&root, cx).await;
    let handle = buffer(&project, &file, cx).await;
    for (earlier, later) in [
        ("two\n", "three\n"),
        ("a much longer first revision\n", "short\n"),
        ("first\n", "终版\n"),
    ] {
        let mut saves = Vec::new();
        for content in [earlier, later] {
            handle.update(cx, |buffer, cx| buffer.set_text(content, cx));
            saves.push(project.update(cx, |project, cx| project.save_buffer(handle.clone(), cx)));
        }
        for save in saves.into_iter().rev() {
            save.await.expect("both saves");
        }
        assert_eq!(
            fs::read_to_string(&file).expect("last request"),
            later.replace('\n', "\r\n")
        );
        handle.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), later);
            assert!(!buffer.is_dirty() && !buffer.has_conflict());
        });
    }
    handle.update(cx, |buffer, cx| buffer.set_text("saving\n", cx));
    let save = project.update(cx, |project, cx| project.save_buffer(handle.clone(), cx));
    handle.update(cx, |buffer, cx| buffer.set_text("typed later\n", cx));
    save.await.expect("earlier version");
    assert_eq!(
        fs::read_to_string(&file).expect("frozen text"),
        "saving\r\n"
    );
    handle.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "typed later\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
    });
}
#[gpui::test]
async fn local_history_save_all_awaits_good_writes_when_one_buffer_has_no_file(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let path = root.join("src/Good.txt");
    fs::write(&path, "original").expect("input");
    let (project, _) = open(&root, cx).await;
    let good = buffer(&project, &path, cx).await;
    good.update(cx, |buffer, cx| buffer.set_text("changed", cx));
    let scratch = project.update(cx, |project, cx| {
        project.create_local_buffer("unbound", None, false, cx)
    });
    let outcome = project
        .update(cx, |project, cx| {
            project.save_buffers([good.clone(), scratch].into_iter().collect(), cx)
        })
        .await;
    assert!(outcome.is_err(), "unbound buffer cannot be written");
    assert_eq!(
        fs::read_to_string(&path).expect("completed write"),
        "changed"
    );
    assert!(!good.read_with(cx, |buffer, _| buffer.is_dirty()));
}

#[gpui::test]
async fn local_history_concurrent_save_as_does_not_redirect_the_same_untitled_buffer(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let (project, tree) = open(&root, cx).await;
    let handle = project.update(cx, |project, cx| {
        project.create_local_buffer("first", None, false, cx)
    });
    let request = |name: &str, cx: &mut TestAppContext| {
        let location = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str(name).expect("path").into(),
        };
        project.update(cx, |project, cx| {
            project.save_buffer_as(handle.clone(), location, cx)
        })
    };
    let first = request("src/First.txt", cx);
    handle.update(cx, |buffer, cx| buffer.set_text("second", cx));
    let second = request("src/Second.txt", cx);
    first.await.expect("first save as");
    assert!(
        second.await.is_err(),
        "a second request used an obsolete source path"
    );
    assert_eq!(
        fs::read_to_string(root.join("src/First.txt")).expect("first"),
        "first"
    );
    assert!(!root.join("src/Second.txt").exists());
    handle.read_with(cx, |buffer, cx| {
        assert_eq!(
            buffer.file().expect("file").path().as_unix_str(),
            "src/First.txt"
        );
        assert_eq!(buffer.text(), "second");
        assert!(buffer.is_dirty());
        assert!(
            buffer
                .file()
                .expect("file")
                .as_local()
                .expect("local")
                .abs_path(cx)
                .starts_with(&root)
        );
    });
}
#[gpui::test]
async fn local_history_consecutive_saves_are_durable_and_undoable_after_reopen(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let file = root.join("src/Order.txt");
    fs::write(&file, "one\r\n").expect("input");
    {
        let (project, tree) = open(&root, cx).await;
        let document = buffer(&project, &file, cx).await;
        let mut pending = Vec::new();
        for content in ["two\n", "three\n"] {
            document.update(cx, |buffer, cx| buffer.set_text(content, cx));
            pending
                .push(project.update(cx, |project, cx| project.save_buffer(document.clone(), cx)));
        }
        for save in pending {
            save.await.expect("save in request order");
        }
        assert_eq!(fs::read_to_string(&file).expect("disk"), "three\r\n");
        document.read_with(cx, |buffer, _| {
            assert!(!buffer.is_dirty());
            assert_eq!(buffer.text(), "three\n");
        });
        let saved = project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("list");
        assert_eq!(
            saved.len(),
            2,
            "each successful save must retain the correct preimage"
        );
    }
    cx.run_until_parked();
    let (project, tree) = open(&root, cx).await;
    let entries = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("reload");
    let [latest, earliest] = entries.as_slice() else {
        panic!("both saves must survive reload");
    };
    assert!(latest.timestamp >= earliest.timestamp);
    let inspect = |entry: &HistoryEntry, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.read_local_history(tree, entry.id.clone(), cx)
        })
    };
    let recent = inspect(latest, cx).await.expect("recent preview");
    assert!(recent.conflicts.is_empty());
    assert!(recent.changes == [saved(&file, "two\r\n", "three\r\n")]);
    let operation = inspect(earliest, cx).await.expect("previous preview");
    assert!(
        operation.conflicts.is_empty(),
        "both saved versions were verified"
    );
    assert!(operation.changes == [saved(&file, "one\r\n", "three\r\n")]);
    assert_eq!(
        fs::read_to_string(&file).expect("read-only preview"),
        "three\r\n"
    );
    project
        .update(cx, |project, cx| {
            project.restore_local_history(operation, vec![0], cx)
        })
        .await
        .expect("restore earlier save");
    assert_eq!(fs::read_to_string(&file).expect("restored"), "one\r\n");
    let undo = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("history after restore");
    assert_eq!(undo.len(), 3);
    let reverse = inspect(undo.first().expect("undo entry"), cx)
        .await
        .expect("undo preview");
    assert!(reverse.conflicts.is_empty());
    assert!(reverse.changes == [saved(&file, "three\r\n", "one\r\n")]);
    project
        .update(cx, |project, cx| {
            project.restore_local_history(reverse, vec![0], cx)
        })
        .await
        .expect("undo");
    assert_eq!(fs::read_to_string(&file).expect("undo saved"), "three\r\n");
}

#[gpui::test]
async fn local_history_tracks_moves_and_missing_files_without_overwriting_new_occupants(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let initial = root.join("src/record.txt");
    let moved = root.join("src/invoice.txt");
    fs::write(&initial, "kept").expect("input");
    {
        let (project, tree) = open(&root, cx).await;
        let entry = project.read_with(cx, |project, cx| {
            let path = project.find_project_path(&initial, cx).expect("entry");
            project.entry_for_path(&path, cx).expect("file").id
        });
        let destination = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str("src/invoice.txt")
                .expect("relative")
                .into(),
        };
        project
            .update(cx, |project, cx| {
                project.rename_entry(entry, destination.clone(), cx)
            })
            .await
            .expect("rename");
        assert!(moved.exists() && !initial.exists());
        let id = project.read_with(cx, |project, cx| {
            project.entry_for_path(&destination, cx).expect("moved").id
        });
        project
            .update(cx, |project, cx| project.delete_entry(id, cx))
            .expect("removable")
            .await
            .expect("delete");
        assert!(!moved.exists());
        let entries = project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("entries");
        assert_eq!(
            entries.len(),
            2,
            "one move and one delete must be recoverable"
        );
    }
    cx.run_until_parked();
    let (project, tree) = open(&root, cx).await;
    let entries = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("entries");
    let [deletion, _rename] = entries.as_slice() else {
        panic!("deletion and move history");
    };
    let inspect = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.read_local_history(tree, deletion.id.clone(), cx)
        })
    };
    let operation = inspect(cx).await.expect("deleted preview");
    assert!(operation.conflicts.is_empty());
    let file = operation.changes.first().expect("missing file");
    assert_eq!(file.old_path.as_deref(), Some(moved.as_path()));
    assert!(file.new_path.is_none());
    assert_eq!(file.before, "kept");
    fs::write(&moved, "concurrent").expect("new occupant");
    assert!(
        project
            .update(cx, |project, cx| project.restore_local_history(
                operation,
                vec![0],
                cx
            ))
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(&moved).expect("untouched"), "concurrent");
    fs::rename(&moved, root.join("external.txt")).expect("move our fixture away");
    let operation = inspect(cx).await.expect("fresh preview");
    project
        .update(cx, |project, cx| {
            project.restore_local_history(operation, vec![0], cx)
        })
        .await
        .expect("restore deletion");
    assert_eq!(fs::read_to_string(&moved).expect("restored"), "kept");
}

#[gpui::test]
async fn local_history_ordinary_saves_filter_before_and_after_content_without_losing_the_save(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let source = root.join("src/valid.txt");
    let hidden = root.join("src/.hidden.txt");
    let generated = root.join("build/generated.txt");
    let ignored = root.join("src/omit.txt");
    fs::create_dir_all(root.join("build")).expect("excluded folder");
    fs::create_dir_all(root.join(".git")).expect("fixture repository");
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("fixture branch");
    fs::write(root.join(".gitignore"), "omit.txt\n").expect("ignore");
    for path in [&source, &hidden, &generated, &ignored] {
        fs::write(path, "original").expect("input");
    }
    let (project, tree) = open(&root, cx).await;
    let write = |buffer: Entity<Buffer>, text: &str, cx: &mut TestAppContext| {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        project.update(cx, |project, cx| project.save_buffer(buffer, cx))
    };
    for path in [&hidden, &generated, &ignored] {
        let handle = buffer(&project, path, cx).await;
        write(handle, "updated", cx)
            .await
            .expect("save without retention");
        assert_eq!(fs::read_to_string(path).expect("saved contents"), "updated");
    }
    let editor = buffer(&project, &source, cx).await;
    for text in ["original", "password = sample-only", "harmless"] {
        write(editor.clone(), text, cx).await.expect("save");
        assert_eq!(fs::read_to_string(&source).expect("written"), text);
    }
    let entries = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("entries");
    assert!(
        entries.is_empty(),
        "hidden, ignored, generated, unchanged and redacted bodies must not be retained"
    );
    write(editor, "final", cx).await.expect("regular save");
    let entries = project
        .update(cx, |project, cx| project.local_history(tree, cx))
        .await
        .expect("final entry");
    assert_eq!(entries.len(), 1);
}
async fn history_for(
    project: &Entity<Project>,
    tree: WorktreeId,
    path: &str,
    cx: &mut TestAppContext,
) -> Vec<HistoryEntry> {
    let location = ProjectPath {
        worktree_id: tree,
        path: RelPath::from_unix_str(path).expect("scope").into(),
    };
    project
        .update(cx, |project, cx| project.local_history_for(location, cx))
        .await
        .expect("scoped history")
        .entries
}

#[gpui::test]
async fn local_history_earlier_save_restores_the_open_document_and_preserves_undo(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let file = root.join("src/Order.txt");
    let neighbor = root.join("src/Another.txt");
    fs::write(&file, "original\r\n").expect("seed");
    fs::write(&neighbor, "unrelated").expect("other");
    let (project, tree) = open(&root, cx).await;
    let document = buffer(&project, &file, cx).await;
    for value in ["second\n", "second\n", "third\n"] {
        document.update(cx, |buffer, cx| buffer.set_text(value, cx));
        project
            .update(cx, |project, cx| project.save_buffer(document.clone(), cx))
            .await
            .expect("save");
    }
    let other = buffer(&project, &neighbor, cx).await;
    other.update(cx, |buffer, cx| buffer.set_text("neighbor", cx));
    project
        .update(cx, |project, cx| project.save_buffer(other, cx))
        .await
        .expect("save neighbor");
    assert_eq!(history_for(&project, tree, "src", cx).await.len(), 3);
    let entries = history_for(&project, tree, "src/Order.txt", cx).await;
    assert_eq!(
        entries.len(),
        2,
        "an unchanged save must not hide or duplicate a revision"
    );
    let first = entries.last().expect("earliest");
    let operation = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, first.id.clone(), cx)
        })
        .await
        .expect("preview");
    assert!(operation.conflicts.is_empty());
    let inverse = project
        .update(cx, |project, cx| {
            project.restore_file_history(operation, cx)
        })
        .await
        .expect("restore");
    cx.run_until_parked();
    assert_eq!(
        fs::read_to_string(&file).expect("restored disk"),
        "original\r\n"
    );
    assert_eq!(buffer(&project, &file, cx).await, document);
    document.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "original\n");
        assert_eq!(buffer.line_ending(), text::LineEnding::Windows);
        assert!(!buffer.has_conflict() && !buffer.read_only() && !buffer.is_dirty());
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "third\n");
        assert!(buffer.is_dirty());
    });
    let reversed = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, inverse, cx)
        })
        .await
        .expect("inverse preview");
    assert_eq!(reversed.entry.source, HistorySource::Restore);
    assert_eq!(reversed.conflicts, [0]);
    assert_eq!(
        reversed.changes.first().expect("conflict").after,
        "third\n",
        "the diff must show the current unsaved edit"
    );
    assert!(
        project
            .update(cx, |project, cx| project.restore_file_history(reversed, cx))
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(&file).expect("disk unchanged"),
        "original\r\n"
    );
    assert_eq!(
        fs::read_to_string(&neighbor).expect("other unchanged"),
        "neighbor"
    );
}

#[gpui::test]
async fn local_history_rename_follows_the_file_and_does_not_redirect_other_editors(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let first = root.join("src/Old.txt");
    let last = root.join("src/Renamed.txt");
    fs::write(&first, "first").expect("seed");
    let (project, tree) = open(&root, cx).await;
    let editor = buffer(&project, &first, cx).await;
    editor.update(cx, |buffer, cx| buffer.set_text("current", cx));
    project
        .update(cx, |project, cx| project.save_buffer(editor.clone(), cx))
        .await
        .expect("save");
    let id = project.read_with(cx, |project, cx| {
        let original = project.find_project_path(&first, cx).expect("path");
        project.entry_for_path(&original, cx).expect("file").id
    });
    let destination = ProjectPath {
        worktree_id: tree,
        path: RelPath::from_unix_str("src/Renamed.txt")
            .expect("destination")
            .into(),
    };
    project
        .update(cx, |project, cx| project.rename_entry(id, destination, cx))
        .await
        .expect("rename");
    cx.run_until_parked();
    let history = history_for(&project, tree, "src/Renamed.txt", cx).await;
    assert_eq!(history.len(), 2, "the old save belongs to the renamed file");
    let revision = history.last().expect("save");
    let inspect = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.read_local_history(tree, revision.id.clone(), cx)
        })
    };
    let old = inspect(cx).await.expect("history");
    editor.update(cx, |buffer, cx| {
        buffer.finalize_last_transaction();
        buffer.edit([(0..0, "new")], None, cx);
        buffer.finalize_last_transaction();
        assert!(buffer.undo(cx).is_some());
    });
    assert!(
        project
            .update(cx, |project, cx| project.restore_file_history(old, cx))
            .await
            .is_err()
    );
    let fresh = inspect(cx).await.expect("fresh preview");
    assert!(fresh.conflicts.is_empty());
    let inverse = project
        .update(cx, |project, cx| project.restore_file_history(fresh, cx))
        .await
        .expect("restore name and contents");
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(&first).expect("original"), "first");
    assert!(!last.exists());
    assert_eq!(buffer(&project, &first, cx).await, editor);
    let reverse = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, inverse, cx)
        })
        .await
        .expect("inverse");
    project
        .update(cx, |project, cx| project.restore_file_history(reverse, cx))
        .await
        .expect("reverse move");
    cx.run_until_parked();
    assert_eq!(buffer(&project, &last, cx).await, editor);
    assert_eq!(fs::read_to_string(&last).expect("current"), "current");
    assert!(!first.exists());
}

#[gpui::test]
async fn local_history_deleted_directory_restores_only_the_recorded_files(cx: &mut TestAppContext) {
    let (_temporary, root) = setup(cx);
    let directory = root.join("src/orders");
    fs::create_dir_all(directory.join("nested")).expect("folders");
    let first = directory.join("one.txt");
    let second = directory.join("nested/two.txt");
    fs::write(&first, "one").expect("first");
    fs::write(&second, "two").expect("second");
    fs::write(directory.join(".skip"), "private").expect("excluded");
    let (project, tree) = open(&root, cx).await;
    let id = project.read_with(cx, |project, cx| {
        let path = project
            .find_project_path(&directory, cx)
            .expect("directory");
        project.entry_for_path(&path, cx).expect("folder").id
    });
    project
        .update(cx, |project, cx| project.delete_entry(id, cx))
        .expect("delete")
        .await
        .expect("deleted");
    assert!(!directory.exists());
    let history = history_for(&project, tree, "src", cx).await;
    let [deletion] = history.as_slice() else {
        panic!("one deletion")
    };
    assert_eq!(deletion.file_count, 2);
    let preview = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, deletion.id.clone(), cx)
        })
        .await
        .expect("deleted content");
    assert!(preview.conflicts.is_empty());
    assert!(
        project
            .update(cx, |project, cx| project.restore_local_history(
                preview.clone(),
                vec![0],
                cx
            ))
            .await
            .is_err()
    );
    assert!(!directory.exists());
    let inverse = project
        .update(cx, |project, cx| project.restore_file_history(preview, cx))
        .await
        .expect("restore both");
    assert_eq!(fs::read_to_string(&first).expect("first"), "one");
    assert_eq!(fs::read_to_string(&second).expect("second"), "two");
    assert!(!directory.join(".skip").exists());
    let independent = directory.join("other.txt");
    fs::write(&independent, "not in history").expect("independent file");
    let undo = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, inverse, cx)
        })
        .await
        .expect("undo preview");
    project
        .update(cx, |project, cx| project.restore_file_history(undo, cx))
        .await
        .expect("undo");
    assert!(!first.exists() && !second.exists());
    assert_eq!(
        fs::read_to_string(independent).expect("other"),
        "not in history"
    );
}

#[gpui::test]
async fn local_history_pending_save_as_cannot_recreate_a_deleted_or_moved_target(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let source = root.join("src/Source.txt");
    fs::write(&source, "source body").expect("source");
    for name in ["delete", "move"] {
        fs::write(root.join("src").join(name), "previous").expect("entry");
    }
    let (project, tree) = open(&root, cx).await;
    let editor = buffer(&project, &source, cx).await;
    for name in ["delete", "move"] {
        let destination = root.join("src").join(name);
        let path = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str(&format!("src/{name}"))
                .expect("path")
                .into(),
        };
        let id = project.read_with(cx, |project, cx| {
            project.entry_for_path(&path, cx).expect("file").id
        });
        let save = |cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project.save_buffer_as(editor.clone(), path.clone(), cx)
            })
        };
        let waiting = if name == "delete" {
            let remove = project
                .update(cx, |project, cx| project.delete_entry(id, cx))
                .expect("delete");
            let pending = save(cx);
            remove.await.expect("first deletion");
            pending
        } else {
            let to = ProjectPath {
                worktree_id: tree,
                path: RelPath::from_unix_str("src/new").expect("renamed").into(),
            };
            let rename = project.update(cx, |project, cx| project.rename_entry(id, to, cx));
            let pending = save(cx);
            rename.await.expect("first move");
            pending
        };
        assert!(
            waiting.await.is_err(),
            "save-as reused a stale {name} destination"
        );
        assert!(!destination.exists());
        assert_eq!(fs::read_to_string(&source).expect("source"), "source body");
    }
    assert_eq!(
        fs::read_to_string(root.join("src/new")).expect("moved"),
        "previous"
    );
}

#[gpui::test]
async fn local_history_deleted_open_document_cannot_be_overwritten_after_user_clears_it(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let file = root.join("src/Item.txt");
    fs::write(&file, "saved").expect("source");
    let (project, tree) = open(&root, cx).await;
    let handle = buffer(&project, &file, cx).await;
    let id = project.read_with(cx, |project, cx| {
        let path = project.find_project_path(&file, cx).expect("path");
        project.entry_for_path(&path, cx).expect("file").id
    });
    project
        .update(cx, |project, cx| project.delete_entry(id, cx))
        .expect("delete")
        .await
        .expect("deleted");
    cx.run_until_parked();
    let history = history_for(&project, tree, "src", cx).await;
    let operation = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, history.first().expect("deletion").id.clone(), cx)
        })
        .await
        .expect("preview deletion");
    handle.update(cx, |buffer, cx| {
        buffer.finalize_last_transaction();
        buffer.set_text("", cx);
        buffer.finalize_last_transaction();
        assert!(buffer.has_unsaved_edits());
    });
    assert!(
        project
            .update(cx, |project, cx| project
                .restore_file_history(operation.clone(), cx))
            .await
            .is_err(),
        "empty deleted buffer still has edits"
    );
    assert!(!file.exists());
    handle.update(cx, |buffer, cx| {
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "saved");
    });
    assert!(
        project
            .update(cx, |project, cx| project
                .restore_file_history(operation, cx))
            .await
            .is_err(),
        "editing then undoing must retire the old confirmation"
    );
    assert!(!file.exists());
}

#[cfg(unix)]
#[gpui::test]
async fn local_history_restore_does_not_revert_a_later_permissions_change(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (_temporary, root) = setup(cx);
    let path = root.join("src/Order.txt");
    fs::write(&path, "before").expect("source");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("original permissions");
    let (project, tree) = open(&root, cx).await;
    let handle = buffer(&project, &path, cx).await;
    handle.update(cx, |buffer, cx| buffer.set_text("after", cx));
    project
        .update(cx, |project, cx| project.save_buffer(handle, cx))
        .await
        .expect("save");
    let entries = history_for(&project, tree, "src", cx).await;
    let op = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, entries.first().expect("entry").id.clone(), cx)
        })
        .await
        .expect("preview");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("restrict");
    assert!(
        project
            .update(cx, |project, cx| project.restore_file_history(op, cx))
            .await
            .is_err()
    );
    assert_eq!(
        fs::metadata(&path).expect("file").permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), "after");
}

#[gpui::test]
async fn local_history_save_as_uses_the_destination_and_filters_private_sources(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let source = root.join("src/original.txt");
    let destination = root.join("src/existing.txt");
    let hidden = root.join("src/.internal");
    fs::write(&source, "source").expect("source");
    fs::write(&destination, "existing").expect("destination");
    fs::write(&hidden, "not recorded").expect("excluded");
    let (project, tree) = open(&root, cx).await;
    let location = |name: &str| ProjectPath {
        worktree_id: tree,
        path: RelPath::from_unix_str(name).expect("name").into(),
    };
    let document = buffer(&project, &source, cx).await;
    document.update(cx, |buffer, cx| buffer.set_text("new destination", cx));
    project
        .update(cx, |project, cx| {
            project.save_buffer_as(document.clone(), location("src/existing.txt"), cx)
        })
        .await
        .expect("save as");
    let unnamed = project.update(cx, |project, cx| {
        project.create_local_buffer("new file", None, false, cx)
    });
    project
        .update(cx, |project, cx| {
            project.save_buffer_as(unnamed, location("src/new.txt"), cx)
        })
        .await
        .expect("create");
    let excluded = buffer(&project, &hidden, cx).await;
    project
        .update(cx, |project, cx| {
            project.save_buffer_as(excluded, location("src/public.txt"), cx)
        })
        .await
        .expect("save without history");
    let records = history_for(&project, tree, "src", cx).await;
    assert_eq!(records.len(), 2);
    assert!(
        history_for(&project, tree, "src/original.txt", cx)
            .await
            .is_empty()
    );
    assert!(
        history_for(&project, tree, "src/public.txt", cx)
            .await
            .is_empty()
    );
    let [create, save] = records.as_slice() else {
        panic!("two saves")
    };
    assert_eq!(create.source, HistorySource::Create);
    assert_eq!(save.source, HistorySource::Save);
    let preview = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, save.id.clone(), cx)
        })
        .await
        .expect("preview");
    assert!(preview.changes == [saved(&destination, "existing", "new destination")]);
    project
        .update(cx, |project, cx| project.restore_file_history(preview, cx))
        .await
        .expect("restore previous destination");
    assert_eq!(
        fs::read_to_string(source).expect("preserved source"),
        "source"
    );
    assert_eq!(
        fs::read_to_string(destination).expect("restored"),
        "existing"
    );
    document.read_with(cx, |buffer, _| assert_eq!(buffer.text(), "existing"));
    let operation = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, create.id.clone(), cx)
        })
        .await
        .expect("created file");
    let undo = project
        .update(cx, |project, cx| {
            project.restore_file_history(operation, cx)
        })
        .await
        .expect("reverse creation");
    assert!(!root.join("src/new.txt").exists());
    let restore = project
        .update(cx, |project, cx| project.read_local_history(tree, undo, cx))
        .await
        .expect("inverse");
    project
        .update(cx, |project, cx| project.restore_file_history(restore, cx))
        .await
        .expect("recover new file");
    assert_eq!(
        fs::read_to_string(root.join("src/new.txt")).expect("file restored"),
        "new file"
    );
}

#[gpui::test]
async fn local_history_search_reads_only_selected_historical_text_and_never_expands_the_operation(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let stock = root.join("src/Stock.txt");
    let price = root.join("src/Price.txt");
    fs::write(&stock, "Widget Δelta").expect("stock");
    fs::write(&price, "Independent tariff").expect("price");
    let (project, tree) = open(&root, cx).await;
    let stock_editor = buffer(&project, &stock, cx).await;
    let price_editor = buffer(&project, &price, cx).await;
    let changes = [stock_editor, price_editor]
        .map(|document| {
            let before = document.update(cx, |buffer, cx| {
                let saved = buffer.text_snapshot();
                buffer.set_text("revised", cx);
                saved
            });
            (document, before)
        })
        .to_vec();
    let id = project
        .update(cx, |project, cx| {
            project.record_buffer_history(HistorySource::Replace, changes, cx)
        })
        .await
        .expect("batch");
    let find = |name: &str, term: &str, cx: &mut TestAppContext| {
        let scope = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str(name).expect("scope").into(),
        };
        project.update(cx, |project, cx| {
            project.search_local_history(scope, term.into(), cx)
        })
    };
    let matches = find("src/Stock.txt", "δELTA", cx).await.expect("old body");
    assert_eq!(matches.entries.len(), 1);
    let entry = matches.entries.first().expect("stock");
    assert_eq!(entry.id, id);
    assert_eq!(entry.file_count, 2, "a match must keep the original group");
    assert_eq!(entry.primary_path, "src/Stock.txt");
    for query in ["tariff", "PRICE", "revised"] {
        assert!(
            find("src/Stock.txt", query, cx)
                .await
                .expect("filter")
                .entries
                .is_empty()
        );
    }
    for query in ["TARIFF", "price", "WidGet"] {
        let matches = find("src", query, cx).await.expect("directory");
        assert_eq!(matches.entries.first().expect("match").id, id);
    }
    assert!(
        find("src_other", "widget", cx)
            .await
            .expect("outside")
            .entries
            .is_empty()
    );
}

#[gpui::test]
async fn local_history_identical_state_does_not_replace_the_file_or_add_a_restore(
    cx: &mut TestAppContext,
) {
    let (_temp, root) = setup(cx);
    let path = root.join("src/Equal.txt");
    fs::write(&path, "initial").expect("seed");
    let (project, tree) = open(&root, cx).await;
    let handle = buffer(&project, &path, cx).await;
    for text in ["changed", "initial"] {
        handle.update(cx, |buffer, cx| buffer.set_text(text, cx));
        project
            .update(cx, |project, cx| project.save_buffer(handle.clone(), cx))
            .await
            .expect("save");
    }
    let entries = history_for(&project, tree, "src", cx).await;
    let oldest = entries.last().expect("first save");
    let revision = project
        .update(cx, |project, cx| {
            project.read_local_history(tree, oldest.id.clone(), cx)
        })
        .await
        .expect("matching revision");
    assert!(revision.conflicts.is_empty());
    let modified = fs::metadata(&path)
        .expect("source")
        .modified()
        .expect("mtime");
    assert!(
        project
            .update(cx, |project, cx| project.restore_file_history(revision, cx))
            .await
            .is_err()
    );
    assert_eq!(
        fs::metadata(&path)
            .expect("preserved")
            .modified()
            .expect("mtime"),
        modified
    );
    assert_eq!(history_for(&project, tree, "src", cx).await, entries);
}

#[gpui::test]
async fn local_history_queued_saves_cannot_repopulate_a_cleared_or_revoked_history(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let file = root.join("src/note.txt");
    fs::write(&file, "start").expect("input");
    let (project, tree) = open(&root, cx).await;
    let editor = buffer(&project, &file, cx).await;
    let (store, trust) = project.read_with(cx, |project, cx| {
        (
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
        )
    });
    let save = |text: &'static str, cx: &mut TestAppContext| {
        editor.update(cx, |buffer, cx| buffer.set_text(text, cx));
        project.update(cx, |project, cx| project.save_buffer(editor.clone(), cx))
    };
    save("first", cx).await.expect("initial save");
    assert_eq!(
        history_for(&project, tree, "src/note.txt", cx).await.len(),
        1
    );
    let earlier = save("second", cx);
    let later = save("third", cx);
    project
        .update(cx, |project, cx| project.clear_local_history(tree, cx))
        .await
        .expect("clear");
    later.await.expect("save after earlier");
    earlier.await.expect("earlier save");
    assert_eq!(fs::read_to_string(&file).expect("disk"), "third");
    assert!(
        history_for(&project, tree, "src/note.txt", cx)
            .await
            .is_empty()
    );

    let pending = save("fourth", cx);
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        );
        trust.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        );
    });
    pending
        .await
        .expect("ordinary save does not require recording");
    assert_eq!(fs::read_to_string(&file).expect("disk"), "fourth");
    assert!(
        history_for(&project, tree, "src/note.txt", cx)
            .await
            .is_empty()
    );
    save("last", cx).await.expect("fresh request");
    assert_eq!(
        history_for(&project, tree, "src/note.txt", cx).await.len(),
        1
    );
}

#[gpui::test]
async fn local_history_rechecks_ignore_rules_for_a_deleted_file_after_reopen(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let source = root.join("src/removed.txt");
    fs::create_dir_all(root.join(".git")).expect("fixture repository");
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("fixture branch");
    fs::write(&source, "prior text").expect("source");
    let deletion = {
        let (project, tree) = open(&root, cx).await;
        let entry = project.read_with(cx, |project, cx| {
            let path = project.find_project_path(&source, cx).expect("source path");
            project.entry_for_path(&path, cx).expect("known entry").id
        });
        project
            .update(cx, |project, cx| project.delete_entry(entry, cx))
            .expect("removable")
            .await
            .expect("delete");
        let mut entries = history_for(&project, tree, "src/removed.txt", cx).await;
        entries.pop().expect("recorded deletion")
    };
    cx.run_until_parked();
    fs::write(root.join("src/.gitignore"), "/removed.txt\n").expect("changed ignore rules");
    {
        let (project, tree) = open(&root, cx).await;
        assert!(
            project
                .update(cx, |project, cx| project.read_local_history(
                    tree,
                    deletion.id.clone(),
                    cx
                ))
                .await
                .is_err()
        );
        assert!(history_for(&project, tree, "src", cx).await.is_empty());
    }
    cx.run_until_parked();
    fs::remove_file(root.join("src/.gitignore")).expect("unignore fixture");
    let (project, tree) = open(&root, cx).await;
    assert!(history_for(&project, tree, "src", cx).await.is_empty());
    assert!(!source.exists());
}

#[gpui::test]
async fn local_history_rollback_keeps_a_replaced_file_with_identical_text_and_time(
    cx: &mut TestAppContext,
) {
    use crate::refactoring::disk;

    let (_temporary, root) = setup(cx);
    let filesystem = ::fs::RealFs::new(None, cx.executor());
    let target = root.join("src/note.txt");
    let change = HistoryChange {
        old_path: None,
        new_path: Some(target.clone()),
        before: String::new(),
        after: "same text".to_owned(),
    };
    let mut journal = disk::Journal::new(filesystem.clone(), root.as_path().into());
    let published = journal
        .write(0, &change, None, None)
        .await
        .expect("commit")
        .expect("new file");
    let modified = fs::metadata(&target)
        .expect("published")
        .modified()
        .expect("time");
    // Keep the first inode alive so even filesystems with immediate inode reuse
    // have to allocate a different one for the competing writer.
    fs::rename(&target, root.join("src/moved.txt")).expect("concurrent move");
    fs::write(&target, &change.after).expect("replacement");
    fs::File::options()
        .write(true)
        .open(&target)
        .expect("open replacement")
        .set_modified(modified)
        .expect("match time");
    let (_, other) = disk::read(filesystem.as_ref(), &root, &target)
        .await
        .expect("read")
        .expect("replacement");
    assert_eq!(other.mtime, published.mtime);
    assert_ne!(other.inode, published.inode);
    assert!(journal.rollback(&[change], &[None]).await.is_err());
    let (contents, current) = disk::read(filesystem.as_ref(), &root, &target)
        .await
        .expect("read retained")
        .expect("retained replacement");
    assert_eq!(contents, "same text");
    assert_eq!(current, other);
}

#[gpui::test]
async fn local_history_unchanged_save_after_reopen_cannot_republish_a_private_sibling(
    cx: &mut TestAppContext,
) {
    let (_temporary, root) = setup(cx);
    let folder = root.join("src/orders");
    let first = folder.join("public.txt");
    fs::create_dir(&folder).expect("directory");
    fs::write(&first, "public").expect("first");
    fs::write(folder.join("second.txt"), "second").expect("second");
    let inverse = {
        let (project, tree) = open(&root, cx).await;
        let id = project.read_with(cx, |project, cx| {
            let path = project.find_project_path(&folder, cx).expect("path");
            project.entry_for_path(&path, cx).expect("folder").id
        });
        project
            .update(cx, |project, cx| project.delete_entry(id, cx))
            .expect("remove")
            .await
            .expect("deleted");
        let mut history = history_for(&project, tree, "src", cx).await;
        let deletion = history.pop().expect("deletion");
        assert_eq!(deletion.file_count, 2);
        let preview = project
            .update(cx, |project, cx| {
                project.read_local_history(tree, deletion.id, cx)
            })
            .await
            .expect("preview");
        project
            .update(cx, |project, cx| project.restore_file_history(preview, cx))
            .await
            .expect("both files")
    };
    cx.run_until_parked();
    let (project, tree) = open(&root, cx).await;
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_local_settings(
                    tree,
                    settings::LocalSettingsPath::InWorktree(
                        RelPath::from_unix_str("src").expect("directory").into(),
                    ),
                    settings::LocalSettingsKind::Settings,
                    Some(r#"{"private_files":["**/second.txt"]}"#),
                    cx,
                )
                .expect("new privacy rule");
        });
    });
    cx.run_until_parked();
    let editor = buffer(&project, &first, cx).await;
    project
        .update(cx, |project, cx| project.save_buffer(editor, cx))
        .await
        .expect("unchanged save");
    let scope = project.update(cx, |project, cx| {
        Session::new(project, tree, cx).expect("scope").scope
    });
    let records = scope.list().expect("only examine headers");
    assert!(
        records
            .iter()
            .filter(|record| record.entry.source == HistorySource::Restore)
            .all(|record| record.entry.id == inverse)
    );
    assert!(history_for(&project, tree, "src", cx).await.is_empty());
    assert!(scope.list().expect("pruned group").is_empty());
}
