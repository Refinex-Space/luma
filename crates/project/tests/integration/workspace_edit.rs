use super::{assert_eq, *};
use fs::Fs as _;
use serde_json::Value;

struct Fixture {
    project: Entity<Project>,
    fs: Arc<FakeFs>,
    buffer: Entity<Buffer>,
    server: lsp::FakeLanguageServer,
    _registration: project::lsp_store::OpenLspBufferHandle,
}

impl Fixture {
    async fn new(cx: &mut TestAppContext) -> Self {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/transaction"),
            json!({
                "one.rs": "A base\n", "two.rs": "keep\n", "unicode.rs": "😀text\n"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/transaction").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(rust_lang());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                        lsp::TextDocumentSyncOptions {
                            open_close: Some(true),
                            change: Some(lsp::TextDocumentSyncKind::INCREMENTAL),
                            save: Some(lsp::TextDocumentSyncSaveOptions::SaveOptions(
                                lsp::SaveOptions {
                                    include_text: Some(true),
                                },
                            )),
                            ..Default::default()
                        },
                    )),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let (buffer, registration) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/transaction/one.rs"), cx)
            })
            .await
            .expect("registered document");
        let server = servers.next().await.expect("language server");
        cx.run_until_parked();
        Self {
            project,
            fs,
            buffer,
            server,
            _registration: registration,
        }
    }

    fn dirty(&self, cx: &mut TestAppContext) {
        self.buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..1, "B")], None, cx);
            buffer.finalize_last_transaction();
        });
        cx.run_until_parked();
    }

    async fn apply(&self, changes: Vec<Value>) -> lsp::ApplyWorkspaceEditResponse {
        let params = serde_json::from_value(
            json!({"label":"Workspace refactoring","edit":{"documentChanges":changes}}),
        )
        .expect("valid apply request");
        self.server
            .request::<lsp::request::ApplyWorkspaceEdit>(params, Duration::from_secs(15))
            .await
            .into_response()
            .expect("workspace edit receipt")
    }

    async fn disk(&self, name: &str) -> String {
        self.fs.load(&absolute(name)).await.expect("expected file")
    }
}

fn absolute(name: &str) -> PathBuf {
    Path::new(path!("/transaction")).join(name)
}

fn uri_for(name: &str) -> Uri {
    Uri::from_file_path(absolute(name)).expect("fixture URI")
}

fn edit(name: &str, start: u32, end: u32, text: &str) -> Value {
    json!({"textDocument":{"uri":uri_for(name),"version":null},
        "edits":[{"range":{"start":{"line":0,"character":start},"end":{"line":0,"character":end}},"newText": text}]})
}

fn create(name: &str) -> Value {
    json!({"kind":"create","uri":uri_for(name)})
}

fn rename(from: &str, to: &str) -> Value {
    json!({"kind":"rename","oldUri":uri_for(from),"newUri":uri_for(to)})
}

#[gpui::test]
async fn workspace_edit_invalid_tail_keeps_original_disk_dirty_document_and_history(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    let original = fixture.buffer.read_with(cx, |buffer, _| {
        (
            buffer.version(),
            buffer.saved_version().clone(),
            buffer.peek_undo_stack().map(|entry| entry.transaction_id()),
        )
    });
    let writes = fixture.fs.write_count_for_path(absolute("one.rs"));
    let response = fixture
        .apply(vec![
            create("generated/nested/new.rs"),
            edit("one.rs", 0, 1, "C"),
            rename("one.rs", "moved.rs"),
            rename("missing.rs", "never.rs"),
        ])
        .await;
    cx.run_until_parked();
    assert!(!response.applied, "invalid tail must fail");
    assert!(response.failure_reason.is_some());
    assert_eq!(
        fixture.fs.write_count_for_path(absolute("one.rs")),
        writes,
        "preflight must precede the first save"
    );
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert!(!fixture.fs.is_dir(&absolute("generated")).await);
    assert!(!fixture.fs.is_file(&absolute("moved.rs")).await);
    fixture.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
        assert_eq!(
            buffer.file().expect("file").path().as_ref(),
            rel_path("one.rs")
        );
        assert_eq!(
            (
                buffer.version(),
                buffer.saved_version().clone(),
                buffer.peek_undo_stack().map(|entry| entry.transaction_id())
            ),
            original
        );
    });
    fixture.buffer.update(cx, |buffer, cx| {
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "A base\n");
    });
}

#[gpui::test]
async fn workspace_edit_stale_version_preserves_redo_and_other_documents(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    fixture.buffer.update(cx, |buffer, cx| {
        assert!(buffer.undo(cx).is_some());
    });
    let mut stale = edit("two.rs", 0, 1, "X");
    stale["textDocument"]["version"] = json!(1337);
    let response = fixture.apply(vec![edit("one.rs", 0, 1, "C"), stale]).await;
    assert!(!response.applied);
    fixture.buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "A base\n");
        assert!(!buffer.is_dirty());
        assert!(buffer.redo(cx).is_some());
        assert_eq!(buffer.text(), "B base\n");
    });
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
}

#[gpui::test]
async fn workspace_edit_repeated_document_edits_have_one_undo_step(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    let response = fixture
        .apply(vec![
            edit("one.rs", 0, 1, "Alpha"),
            edit("one.rs", 6, 10, "edited"),
        ])
        .await;
    assert!(response.applied, "{:?}", response.failure_reason);
    fixture.buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "Alpha edited\n");
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.redo(cx).is_some());
        assert_eq!(buffer.text(), "Alpha edited\n");
    });
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
}

#[gpui::test]
async fn workspace_edit_rename_keeps_save_point_and_logical_buffer_identity(
    cx: &mut TestAppContext,
) {
    let mut fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    let response = fixture
        .apply(vec![
            edit("one.rs", 0, 1, "C"),
            rename("one.rs", "moved.rs"),
            edit("moved.rs", 0, 1, "D"),
        ])
        .await;
    cx.run_until_parked();
    assert!(response.applied, "{:?}", response.failure_reason);
    let moved = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("moved.rs"), cx)
        })
        .await
        .expect("renamed buffer");
    assert_eq!(moved, fixture.buffer);
    let notification = fixture
        .server
        .receive_notification::<lsp::notification::DidSaveTextDocument>()
        .await;
    assert_eq!(notification.text_document.uri, uri_for("moved.rs"));
    assert_eq!(notification.text.as_deref(), Some("C base\n"));
    assert_eq!(fixture.disk("moved.rs").await, "C base\n");
    assert!(!fixture.fs.is_file(&absolute("one.rs")).await);
    moved.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "D base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.redo(cx).is_some());
        assert_eq!(buffer.text(), "D base\n");
    });
}

#[gpui::test]
async fn workspace_edit_delete_then_edit_and_split_surrogate_are_rejected(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    for changes in [
        vec![
            json!({"kind":"delete","uri":uri_for("two.rs")}),
            edit("two.rs", 0, 0, "late"),
        ],
        vec![edit("one.rs", 0, 1, "C"), edit("unicode.rs", 1, 2, "x")],
    ] {
        let response = fixture.apply(changes).await;
        assert!(!response.applied);
        assert_eq!(fixture.disk("two.rs").await, "keep\n");
        assert_eq!(fixture.disk("unicode.rs").await, "😀text\n");
        assert_eq!(
            fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
            "A base\n"
        );
    }
}

#[gpui::test(iterations = 35)]
async fn workspace_edit_late_failure_restores_original_and_preserves_external_write(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    let baseline = fixture.buffer.read_with(cx, |buffer, _| {
        (
            buffer.version(),
            buffer.saved_version().clone(),
            buffer.peek_undo_stack().map(|entry| entry.transaction_id()),
        )
    });
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fs = fixture.fs.clone();
    fixture.fs.before_load_bytes(absolute("after.rs"), {
        let ran = ran.clone();
        async move {
            // This name is absent until the resource move really happened.
            assert_eq!(
                fs.load(&absolute("after.rs")).await.expect("renamed bytes"),
                "C base\n"
            );
            assert!(fs.is_file(&absolute("created/new.rs")).await);
            fs.insert_file(absolute("two.rs"), b"external".to_vec())
                .await;
            ran.store(true, atomic::Ordering::Release);
        }
        .boxed()
    });
    let result = fixture
        .apply(vec![
            create("created/new.rs"),
            edit("one.rs", 0, 1, "C"),
            rename("one.rs", "after.rs"),
            json!({"kind":"delete","uri":uri_for("two.rs")}),
        ])
        .await;
    cx.run_until_parked();
    assert!(
        ran.load(atomic::Ordering::Acquire),
        "the test must exercise publication, not a preflight rejection: {:?}",
        result.failure_reason
    );
    assert!(!result.applied);
    assert_eq!(fixture.disk("two.rs").await, "external");
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert!(!fixture.fs.is_file(&absolute("after.rs")).await);
    assert!(!fixture.fs.is_dir(&absolute("created")).await);
    assert_eq!(fixture.fs.files_with_contents(&absolute("")).len(), 3);
    fixture.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
        assert_eq!(
            buffer.file().expect("original file").path().as_ref(),
            rel_path("one.rs")
        );
        assert_eq!(
            (
                buffer.version(),
                buffer.saved_version().clone(),
                buffer.peek_undo_stack().map(|entry| entry.transaction_id())
            ),
            baseline
        );
    });
    let retry = fixture.apply(vec![edit("one.rs", 0, 1, "retry")]).await;
    assert!(
        retry.applied,
        "reservation must be released on failure: {:?}",
        retry.failure_reason
    );
}

#[gpui::test]
async fn workspace_edit_create_edit_move_and_continue_editing(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let result = fixture
        .apply(vec![
            create("src/new.rs"),
            edit("src/new.rs", 0, 0, "first"),
            rename("src/new.rs", "target_dir/second.rs"),
            edit("target_dir/second.rs", 5, 5, " second"),
        ])
        .await;
    assert!(result.applied, "{:?}", result.failure_reason);
    cx.run_until_parked();
    assert_eq!(fixture.disk("target_dir/second.rs").await, "first");
    assert!(!fixture.fs.is_file(&absolute("src/new.rs")).await);
    let buffer = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("target_dir/second.rs"), cx)
        })
        .await
        .expect("created document");
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "first second");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
    });
}

#[gpui::test]
async fn workspace_edit_ignored_rename_is_not_a_save_point(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    let mut movement = rename("one.rs", "two.rs");
    movement["options"] = json!({"ignoreIfExists":true});
    let result = fixture.apply(vec![movement]).await;
    assert!(result.applied, "{:?}", result.failure_reason);
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
    assert!(fixture.buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
}

#[gpui::test]
async fn workspace_edit_rejects_outside_resources_and_retains_first_change(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let outside = Path::new(path!("/outside"));
    fixture
        .fs
        .create_dir(outside)
        .await
        .expect("fixture directory");
    let target = outside.join("external.rs");
    let result = fixture
        .apply(vec![
            edit("one.rs", 0, 1, "C"),
            json!({"kind":"create","uri":Uri::from_file_path(&target).expect("absolute file")}),
        ])
        .await;
    assert!(!result.applied);
    assert!(!fixture.fs.is_file(&target).await);
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "A base\n"
    );
}

#[gpui::test]
async fn workspace_edit_rename_cycle_keeps_both_open_identities(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let second = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("two.rs"), cx)
        })
        .await
        .expect("second document");
    let result = fixture
        .apply(vec![
            rename("one.rs", "temporary.rs"),
            rename("two.rs", "one.rs"),
            rename("temporary.rs", "two.rs"),
            edit("one.rs", 0, 4, "other"),
            edit("two.rs", 0, 1, "new"),
        ])
        .await;
    assert!(result.applied, "{:?}", result.failure_reason);
    cx.run_until_parked();
    for (path, original, contents, disk) in [
        ("one.rs", &second, "other\n", "keep\n"),
        ("two.rs", &fixture.buffer, "new base\n", "A base\n"),
    ] {
        let actual = fixture
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer(absolute(path), cx)
            })
            .await
            .expect("open");
        assert_eq!(&actual, original);
        assert_eq!(actual.read_with(cx, |buffer, _| buffer.text()), contents);
        assert_eq!(fixture.disk(path).await, disk);
    }
    assert_eq!(fixture.fs.files_with_contents(&absolute("")).len(), 3);
}

#[derive(Clone, Copy)]
enum Interruption {
    Keystroke,
    LineEnding,
    TrustChanged,
    WorktreeClosed,
}

async fn interrupted_edit(cx: &mut TestAppContext, interruption: Interruption) {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let fixture = Fixture::new(cx).await;
    let (trees, id) = fixture.project.read_with(cx, |project, cx| {
        let tree = project.worktrees(cx).next().expect("fixture worktree");
        (project.worktree_store(), tree.read(cx).id())
    });
    cx.update(|cx| {
        if TrustedWorktrees::try_get_global(cx).is_none() {
            trusted_worktrees::init(Default::default(), cx);
        }
        TrustedWorktrees::try_get_global(cx)
            .expect("permissions")
            .update(cx, |trusted, cx| {
                trusted.trust(&trees, [PathTrust::Worktree(id)].into_iter().collect(), cx);
            });
    });
    fixture.dirty(cx);
    let (observed, waiting) = oneshot::channel();
    let (release, resume) = oneshot::channel::<()>();
    fixture.fs.before_load_bytes(
        absolute("after.rs"),
        async move {
            observed.send(()).expect("waiting for real move");
            resume.await.expect("release filesystem");
        }
        .boxed(),
    );
    let future = fixture.apply(vec![
        edit("one.rs", 0, 1, "C"),
        rename("one.rs", "after.rs"),
        edit("two.rs", 0, 4, "updated"),
    ]);
    futures::pin_mut!(future);
    let request = match future::select(waiting, future).await {
        future::Either::Left((result, request)) => {
            result.expect("move observed");
            request
        }
        future::Either::Right((result, _)) => panic!(
            "edit finished before the intended interruption: {:?}",
            result.failure_reason
        ),
    };
    assert_eq!(fixture.disk("after.rs").await, "C base\n");
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "B base\n"
    );
    match interruption {
        Interruption::LineEnding => fixture.buffer.update(cx, |buffer, cx| {
            buffer.set_line_ending(LineEnding::Windows, cx)
        }),
        Interruption::Keystroke => fixture.buffer.update(cx, |buffer, cx| {
            buffer.edit([(1..1, "!")], None, cx);
            buffer.finalize_last_transaction();
        }),
        Interruption::TrustChanged => cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("permissions")
                .update(cx, |trusted, cx| {
                    trusted.clear_trusted_paths(cx);
                    trusted.trust(&trees, [PathTrust::Worktree(id)].into_iter().collect(), cx);
                })
        }),
        Interruption::WorktreeClosed => fixture.project.update(cx, |project, cx| {
            project.remove_worktree(id, cx);
        }),
    }
    release.send(()).expect("publish blocked step");
    let response = request.await;
    assert!(!response.applied);
    cx.run_until_parked();
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
    assert!(!fixture.fs.is_file(&absolute("after.rs")).await);
    fixture.buffer.read_with(cx, |buffer, _| {
        let expected = if matches!(interruption, Interruption::Keystroke) {
            "B! base\n"
        } else {
            "B base\n"
        };
        assert_eq!(buffer.text(), expected);
        assert!(buffer.has_unsaved_edits());
    });
}

#[gpui::test]
async fn workspace_edit_keystroke_during_publication_preserves_the_users_new_input(
    cx: &mut TestAppContext,
) {
    interrupted_edit(cx, Interruption::Keystroke).await;
}

#[gpui::test]
async fn workspace_edit_revoking_and_regranting_trust_invalidates_pending_edits(
    cx: &mut TestAppContext,
) {
    interrupted_edit(cx, Interruption::TrustChanged).await;
}

#[gpui::test]
async fn workspace_edit_closed_worktree_rolls_back_its_original_files(cx: &mut TestAppContext) {
    interrupted_edit(cx, Interruption::WorktreeClosed).await;
}

#[gpui::test]
async fn workspace_edit_recreates_open_file_without_stranding_a_writable_handle(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let result = fixture
        .apply(vec![
            json!({"kind":"delete","uri":uri_for("one.rs")}),
            create("one.rs"),
            edit("one.rs", 0, 0, "new"),
        ])
        .await;
    assert!(result.applied, "{:?}", result.failure_reason);
    cx.run_until_parked();
    let next = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("one.rs"), cx)
        })
        .await
        .expect("open");
    assert_eq!(next, fixture.buffer);
    assert_eq!(fixture.disk("one.rs").await, "");
    next.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "new");
        assert!(buffer.is_dirty());
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "A base\n");
    });
}

#[gpui::test]
async fn workspace_edit_will_not_reuse_an_open_deleted_name_for_a_different_document(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let result = fixture
        .apply(vec![
            json!({"kind":"delete","uri":uri_for("one.rs")}),
            rename("two.rs", "one.rs"),
        ])
        .await;
    assert!(!result.applied);
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
}

#[gpui::test]
async fn workspace_edit_same_relative_path_in_another_root_updates_file_identity(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let other = Path::new(path!("/destination"));
    fixture
        .fs
        .create_dir(other)
        .await
        .expect("second directory");
    let tree = fixture
        .project
        .update(cx, |project, cx| project.create_worktree(other, true, cx))
        .await
        .expect("second tree");
    let expected = tree.read_with(cx, |tree, _| tree.id());
    let changes = Rc::new(std::cell::Cell::new(0));
    let changes_for_observer = changes.clone();
    let _observer = cx.update(|cx| {
        cx.subscribe(&fixture.buffer, move |_, event: &BufferEvent, _| {
            if matches!(event, BufferEvent::FileHandleChanged) {
                changes_for_observer.set(changes_for_observer.get() + 1);
            }
        })
    });
    let destination = other.join("one.rs");
    let result=fixture.apply(vec![json!({
        "kind":"rename","oldUri":uri_for("one.rs"),"newUri":Uri::from_file_path(&destination).expect("destination")
    })]).await;
    cx.run_until_parked();
    assert!(result.applied, "{:?}", result.failure_reason);
    assert!(
        changes.get() > 0,
        "a worktree change must notify editors even when the relative name and mtime are unchanged"
    );
    fixture.buffer.read_with(cx, |buffer, cx| {
        let file = buffer.file().expect("file");
        assert_eq!(file.path().as_ref(), rel_path("one.rs"));
        assert_eq!(file.worktree_id(cx), expected);
    });
    let reopened = fixture
        .project
        .update(cx, |project, cx| project.open_local_buffer(destination, cx))
        .await
        .expect("reopen");
    assert_eq!(reopened, fixture.buffer);
}

#[gpui::test]
async fn workspace_edit_new_document_uses_empty_file_as_saved_version(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let response = fixture
        .apply(vec![create("fresh.rs"), edit("fresh.rs", 0, 0, "hello")])
        .await;
    assert!(response.applied, "{:?}", response.failure_reason);
    cx.run_until_parked();
    let fresh = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("fresh.rs"), cx)
        })
        .await
        .expect("new file");
    fresh.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "hello");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
        assert!(buffer.saved_mtime().is_some());
    });
    assert_eq!(fixture.disk("fresh.rs").await, "");
    let second = fixture.apply(vec![edit("fresh.rs", 5, 5, " again")]).await;
    assert!(second.applied, "{:?}", second.failure_reason);
    fresh.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "hello again");
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "hello");
        assert!(buffer.undo(cx).is_some());
        assert!(buffer.text().is_empty() && !buffer.has_conflict() && !buffer.is_dirty());
    });
}

#[gpui::test]
async fn workspace_edit_never_implicitly_confirms_annotated_document_or_resource_changes(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let mut annotated = edit("one.rs", 0, 1, "C");
    annotated["edits"][0]["annotationId"] = json!("review");
    for operation in [
        annotated,
        json!({"kind":"delete","uri":uri_for("two.rs"),"annotationId":"review"}),
    ] {
        let request=serde_json::from_value(json!({
            "edit":{"changeAnnotations":{"review":{"label":"Review the changes","needsConfirmation":true}},
                "documentChanges":[create("unwanted.rs"),operation]}
        })).expect("annotation request");
        let response = fixture
            .server
            .request::<lsp::request::ApplyWorkspaceEdit>(request, Duration::from_secs(10))
            .await
            .into_response()
            .expect("receipt");
        assert!(!response.applied);
        assert!(response.failure_reason.is_some());
        assert!(!fixture.fs.is_file(&absolute("unwanted.rs")).await);
        assert_eq!(fixture.disk("two.rs").await, "keep\n");
        assert_eq!(
            fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
            "A base\n"
        );
    }
}

#[gpui::test]
async fn workspace_edit_rechecks_text_only_target_while_other_resources_are_published(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture.fs.pause_events();
    let fs = fixture.fs.clone();
    fixture.fs.before_load_bytes(
        absolute("new.rs"),
        async move {
            fs.insert_file(absolute("one.rs"), b"external revision\n".to_vec())
                .await;
        }
        .boxed(),
    );
    let result = fixture
        .apply(vec![edit("one.rs", 0, 1, "C"), create("new.rs")])
        .await;
    assert_eq!(fixture.disk("one.rs").await, "external revision\n");
    assert!(!result.applied);
    assert!(!fixture.fs.is_file(&absolute("new.rs")).await);
    assert_ne!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "C base\n"
    );
    fixture.fs.unpause_events_and_flush();
}

#[gpui::test]
async fn workspace_edit_line_ending_change_during_rename_rejects_stale_save_point(
    cx: &mut TestAppContext,
) {
    interrupted_edit(cx, Interruption::LineEnding).await;
}

#[gpui::test(iterations = 12)]
async fn workspace_edit_dropped_rename_rolls_back_and_releases_paths(cx: &mut TestAppContext) {
    cancel_rename(cx, false).await;
}

#[gpui::test]
async fn workspace_edit_cancelled_rename_reports_recovery_copy_to_the_user(
    cx: &mut TestAppContext,
) {
    cancel_rename(cx, true).await;
}

async fn cancel_rename(cx: &mut TestAppContext, conflict: bool) {
    let fixture = Fixture::new(cx).await;
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let notifications = notifications.clone();
        cx.subscribe(&fixture.project, move |_, event: &Event, _| {
            if let Event::Toast { message, .. } = event {
                notifications.borrow_mut().push(message.clone());
            }
        })
    });
    fixture.dirty(cx);
    let version = fixture.buffer.read_with(cx, |buffer, _| buffer.version());
    let (observed, waiting) = oneshot::channel();
    let (release, resume) = oneshot::channel::<()>();
    fixture.fs.before_load_bytes(
        absolute("after.rs"),
        async move {
            observed.send(()).expect("observe rename");
            resume.await.expect("resume rename");
        }
        .boxed(),
    );
    let _requests = fixture.server.set_request_handler::<lsp::request::Rename, _, _>(
        |_, _| async move {
            let response: lsp::WorkspaceEdit = serde_json::from_value(json!({
                "documentChanges": [edit("one.rs", 0, 1, "C"), rename("one.rs", "after.rs"), create("never.rs")]
            }))?;
            Ok(Some(response))
        },
    );
    let task = fixture.project.update(cx, |project, cx| {
        project.perform_rename(fixture.buffer.clone(), 0, "C".to_owned(), None, cx)
    });
    let task = match future::select(waiting, task).await {
        future::Either::Left((result, task)) => {
            result.expect("observe before cancellation");
            task
        }
        future::Either::Right((result, _)) => panic!("unexpected completion: {result:?}"),
    };
    assert_eq!(fixture.disk("after.rs").await, "C base\n");
    drop(task);
    cx.run_until_parked();
    if conflict {
        fixture
            .fs
            .insert_file(absolute("one.rs"), b"external".to_vec())
            .await;
    }
    release.send(()).expect("resume mutation");
    cx.run_until_parked();
    if conflict {
        assert_eq!(fixture.disk("one.rs").await, "external");
        assert_eq!(
            fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
            "B base\n"
        );
        let backup = fixture
            .fs
            .files_with_contents(&absolute(""))
            .into_iter()
            .map(|(path, _)| path)
            .find(|path| path.to_string_lossy().contains(".luma-workspace-edit-"))
            .expect("recovery copy");
        assert_eq!(
            fixture.fs.load(&backup).await.expect("backup contents"),
            "A base\n"
        );
        assert!(
            notifications
                .borrow()
                .iter()
                .any(|message| message.contains(&*backup.to_string_lossy())),
            "the cancelled request has no caller left to show the recovery path"
        );
        return;
    }
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert!(!fixture.fs.is_file(&absolute("after.rs")).await);
    assert!(!fixture.fs.is_file(&absolute("never.rs")).await);
    let reopened = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("one.rs"), cx)
        })
        .await
        .expect("reservation released");
    assert_eq!(reopened, fixture.buffer);
    reopened.read_with(cx, |buffer, _| {
        assert_eq!(buffer.version(), version);
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
    });
    fixture
        .project
        .update(cx, |project, cx| project.save_buffer(reopened, cx))
        .await
        .expect("save after cancellation");
    assert_eq!(fixture.disk("one.rs").await, "B base\n");
}

#[gpui::test]
async fn workspace_edit_reserves_directory_descendants_until_commit(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .fs
        .insert_tree(absolute("folder"), json!({"child.rs":"stable"}))
        .await;
    cx.run_until_parked();
    let (observed, waiting) = oneshot::channel();
    let (release, resume) = oneshot::channel::<()>();
    fixture.fs.before_load_bytes(
        absolute("destination/child.rs"),
        async move {
            observed.send(()).expect("observe directory move");
            resume.await.expect("resume directory move");
        }
        .boxed(),
    );
    let future = fixture.apply(vec![rename("folder", "destination")]);
    futures::pin_mut!(future);
    let request = match future::select(waiting, future).await {
        future::Either::Left((result, request)) => {
            result.expect("observe directory");
            request
        }
        future::Either::Right((result, _)) => panic!("unexpected completion: {result:?}"),
    };
    for file in ["folder/child.rs", "destination/child.rs"] {
        let opening = fixture
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer(absolute(file), cx)
            })
            .await;
        assert!(
            opening.is_err(),
            "opening {file} during a rename exposes a transient identity"
        );
    }
    release.send(()).expect("allow publication");
    let response = request.await;
    assert!(response.applied, "{:?}", response.failure_reason);
    let reopened = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("destination/child.rs"), cx)
        })
        .await
        .expect("load after publication");
    assert_eq!(reopened.read_with(cx, |buffer, _| buffer.text()), "stable");
}

#[gpui::test]
async fn workspace_edit_subtree_checks_nested_read_only_rules_before_first_creation(
    cx: &mut TestAppContext,
) {
    use settings::{LocalSettingsKind, LocalSettingsPath};
    let fixture = Fixture::new(cx).await;
    fixture
        .fs
        .insert_tree(absolute("source"), json!({"child.rs":"private result"}))
        .await;
    fixture
        .fs
        .create_dir(&absolute("dest"))
        .await
        .expect("destination");
    cx.run_until_parked();
    let id = fixture.project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("tree").read(cx).id()
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_local_settings(
                id,
                LocalSettingsPath::InWorktree(Arc::from(rel_path("dest"))),
                LocalSettingsKind::Settings,
                Some(r#"{"read_only_files":["**/child.rs"]}"#),
                cx,
            )
            .expect("nested rules");
    });
    cx.run_until_parked();
    let target = ProjectPath {
        worktree_id: id,
        path: rel_path("dest/result/child.rs").into(),
    };
    assert!(
        !fixture
            .project
            .read_with(cx, |project, cx| project.can_modify_entry(&target, cx))
    );
    let operations = vec![create("before.rs"), rename("source", "dest/result")];
    let result = fixture.apply(operations).await;
    assert!(!result.applied);
    assert_eq!(fixture.disk("source/child.rs").await, "private result");
    assert!(!fixture.fs.is_file(&absolute("before.rs")).await);
    assert!(!fixture.fs.is_dir(&absolute("dest/result")).await);
    assert_eq!(fixture.fs.write_count_for_path(absolute("before.rs")), 0);
}

fn document_adapter() -> FakeLspAdapter {
    FakeLspAdapter {
        capabilities: lsp::ServerCapabilities {
            text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                lsp::TextDocumentSyncKind::INCREMENTAL,
            )),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn registered_server(
    mut server: lsp::FakeLanguageServer,
    file: &Path,
) -> lsp::FakeLanguageServer {
    // The adapter is handed to tests as soon as the transport is allocated.
    // Only an open notification proves the document was registered.
    let opened = server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        opened.text_document.uri,
        Uri::from_file_path(file).expect("document URI")
    );
    server
}

#[gpui::test]
async fn workspace_edit_real_watcher_restores_original_bytes_and_retries_with_same_buffer(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();
    let temporary = tempfile::tempdir().expect("temporary workspace");
    let root = temporary
        .path()
        .canonicalize()
        .expect("canonical workspace");
    let source = root.join("one.rs");
    let destination = root.join("after.rs");
    let other = root.join("extra.rs");
    let baseline = b"\xef\xbb\xbfA base\r\n";
    std::fs::write(&source, baseline).expect("source");
    std::fs::write(&other, b"original\n").expect("other file");
    let project = Project::test(RealFs::new(None, cx.executor()), [root.as_path()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp("Rust", document_adapter());
    let (buffer, _registration) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(&source, cx)
        })
        .await
        .expect("registered source");
    let server = registered_server(servers.next().await.expect("server"), &source).await;
    let tree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("project worktree")
    });
    tree.flush_fs_events(cx).await;
    let version = buffer.update(cx, |buffer, cx| {
        assert!(buffer.has_bom());
        assert_eq!(buffer.line_ending(), LineEnding::Windows);
        buffer.edit([(0..1, "B")], None, cx);
        buffer.finalize_last_transaction();
        buffer.version()
    });
    let changed = Rc::new(std::cell::Cell::new(false));
    let subscription = cx.update(|cx| {
        let destination = destination.clone();
        let other = other.clone();
        let changed = changed.clone();
        cx.subscribe(&tree,move |_,event: &worktree::Event,_| {
            if matches!(event, worktree::Event::UpdatedEntries(entries) if entries.iter().any(|(path,_,_)| path.as_ref() == rel_path("after.rs")))
                && !changed.replace(true)
            {
                assert_eq!(std::fs::read(&destination).expect("published version"), b"\xef\xbb\xbfC base\r\n");
                std::fs::write(&other,b"external\n").expect("concurrent save");
            }
        })
    });
    let uri = |file: &Path| Uri::from_file_path(file).expect("file URI");
    let mut update = edit("one.rs", 0, 1, "C");
    update["textDocument"]["uri"] = json!(uri(&source));
    let movement = json!({"kind":"rename","oldUri":uri(&source),"newUri":uri(&destination)});
    let mut second = edit("extra.rs", 0, 8, "changed");
    second["textDocument"]["uri"] = json!(uri(&other));
    let request = |changes: Vec<Value>| {
        serde_json::from_value(json!({"edit":{"documentChanges":changes}})).expect("workspace edit")
    };
    let receipt = server
        .request::<lsp::request::ApplyWorkspaceEdit>(
            request(vec![second, update.clone(), movement.clone()]),
            Duration::from_secs(15),
        )
        .await
        .into_response()
        .expect("rollback receipt");
    tree.flush_fs_events(cx).await;
    drop(subscription);
    assert!(changed.get(), "must reach publication: {receipt:?}");
    assert!(!receipt.applied);
    assert_eq!(std::fs::read(&source).expect("restored version"), baseline);
    assert_eq!(
        std::fs::read(&other).expect("external revision"),
        b"external\n"
    );
    assert!(!destination.exists());
    assert_eq!(std::fs::read_dir(&root).expect("no backups").count(), 2);
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.version(), version);
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict() && buffer.has_bom());
        assert_eq!(
            buffer.file().expect("original identity").path().as_ref(),
            rel_path("one.rs")
        );
    });
    let receipt = server
        .request::<lsp::request::ApplyWorkspaceEdit>(
            request(vec![update, movement]),
            Duration::from_secs(15),
        )
        .await
        .into_response()
        .expect("second receipt");
    assert!(receipt.applied, "{receipt:?}");
    tree.flush_fs_events(cx).await;
    let reopened = project
        .update(cx, |project, cx| {
            project.open_local_buffer(&destination, cx)
        })
        .await
        .expect("reopen after rename");
    assert_eq!(reopened, buffer);
    assert_eq!(
        std::fs::read(&destination).expect("saved version"),
        b"\xef\xbb\xbfC base\r\n"
    );
    assert_eq!(
        std::fs::read_dir(&root).expect("no stale copies").count(),
        2
    );
    reopened.update(cx, |buffer, cx| {
        assert!(!buffer.is_dirty() && !buffer.has_conflict());
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "B base\n");
    });
}

#[gpui::test]
async fn workspace_edit_reusing_a_name_then_retiring_its_old_owner_is_rejected(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let second = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("two.rs"), cx)
        })
        .await
        .expect("second document");
    for replacement in [rename("two.rs", "one.rs"), create("one.rs")] {
        let result = fixture
            .apply(vec![
                rename("one.rs", "temporary.rs"),
                replacement,
                json!({"kind":"delete", "uri":uri_for("temporary.rs")}),
            ])
            .await;
        assert!(!result.applied);
        assert_eq!(fixture.disk("one.rs").await, "A base\n");
        assert_eq!(fixture.disk("two.rs").await, "keep\n");
        assert!(!fixture.fs.is_file(&absolute("temporary.rs")).await);
        for (name, buffer) in [("one.rs", &fixture.buffer), ("two.rs", &second)] {
            let opened = fixture
                .project
                .update(cx, |project, cx| {
                    project.open_local_buffer(absolute(name), cx)
                })
                .await
                .expect("original editor");
            assert_eq!(&opened, buffer);
        }
    }
}

#[gpui::test]
async fn workspace_edit_nested_root_keeps_dirty_document_and_avoids_shadow_buffer(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture
        .fs
        .insert_tree(absolute("nested"), json!({"one.rs":"original"}))
        .await;
    cx.run_until_parked();
    let child = fixture
        .project
        .update(cx, |project, cx| {
            project.create_worktree(absolute("nested"), true, cx)
        })
        .await
        .expect("child worktree");
    let document = fixture
        .project
        .update(cx, |project, cx| {
            project.open_buffer((child.read(cx).id(), rel_path("one.rs")), cx)
        })
        .await
        .expect("child document");
    document.update(cx, |buffer, cx| {
        buffer.edit([(0..8, "draft")], None, cx);
        buffer.finalize_last_transaction();
    });
    cx.run_until_parked();
    let result = fixture
        .apply(vec![
            json!({"kind":"delete","uri":uri_for("nested/one.rs")}),
        ])
        .await;
    assert!(!result.applied);
    assert_eq!(fixture.disk("nested/one.rs").await, "original");
    document.read_with(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "draft");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
        assert_eq!(
            buffer.file().expect("retained document").worktree_id(cx),
            child.read(cx).id()
        );
    });
}

#[gpui::test]
async fn workspace_edit_mixed_endings_compare_normalized_text_but_retain_original_disk_bytes(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let bytes = b"first\r\nsecond\nthird\r\n";
    fixture
        .fs
        .insert_file(absolute("mixed.rs"), bytes.to_vec())
        .await;
    cx.run_until_parked();
    let buffer = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("mixed.rs"), cx)
        })
        .await
        .expect("mixed buffer");
    let result = fixture
        .apply(vec![
            edit("mixed.rs", 0, 5, "FIRST"),
            edit("one.rs", 0, 1, "X"),
        ])
        .await;
    assert!(result.applied, "{result:?}");
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "FIRST\nsecond\nthird\n"
    );
    assert_eq!(
        fixture
            .fs
            .load_bytes(&absolute("mixed.rs"))
            .await
            .expect("unmodified bytes"),
        bytes
    );
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the fixed Luma and IntelliJ platform source snapshot"]
async fn benchmark_workspace_edit_corpus(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    let root = PathBuf::from(std::env::var_os("LUMA_VALUE_FLOW_CORPUS").expect("source snapshot"));
    assert_eq!(root.canonicalize().expect("snapshot"), root);
    assert!(root.ends_with("luma-native-fixtures/corpus"));
    assert!(
        root.join("intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java")
            .is_file()
    );
    let temporary = tempfile::tempdir().expect("isolated resource worktree");
    let scratch = temporary.path().canonicalize().expect("resource directory");
    let project = Project::test(
        RealFs::new(None, cx.executor()),
        [root.as_path(), scratch.as_path()],
        cx,
    )
    .await;
    let tree = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .find(|tree| tree.read(cx).abs_path().as_ref() == root)
            .expect("snapshot root")
    });
    tree.read_with(cx, |tree, _| {
        tree.as_local().expect("local snapshot").scan_complete()
    })
    .await;
    let files = tree.read_with(cx, |tree, _| tree.snapshot().visible_file_count());
    assert!(files >= 16_212, "incomplete snapshot: {files}");
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp("Rust", document_adapter());
    let first = root.join("crates/project/src/project.rs");
    let (_primary, _registration) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(&first, cx)
        })
        .await
        .expect("registered language");
    let server = registered_server(servers.next().await.expect("server"), &first).await;
    let sources = [
        "project/src/project.rs",
        "project/src/buffer_store.rs",
        "project/src/lsp_store.rs",
        "language/src/buffer.rs",
        "editor/src/editor.rs",
        "editor/src/editor_tests.rs",
        "workspace/src/workspace.rs",
        "settings/src/settings_store.rs",
        "worktree/src/worktree.rs",
        "client/src/client.rs",
        "fs/src/fs.rs",
        "text/src/text.rs",
    ]
    .map(|file| root.join("crates").join(file));
    let mut retained = Vec::new();
    for trial in 0..9 {
        let mut edits = sources
            .iter()
            .map(|source| {
                let mut operation = edit("unused", 0, 0, "\n");
                operation["textDocument"]["uri"] =
                    json!(Uri::from_file_path(source).expect("source URI"));
                operation
            })
            .collect::<Vec<_>>();
        let marker = scratch.join(format!("marker-{trial}"));
        let mixed = trial % 2 == 1;
        if mixed {
            edits.push(
                json!({"kind":"create","uri":Uri::from_file_path(&marker).expect("marker URI")}),
            );
        }
        let params =
            serde_json::from_value(json!({"edit":{"documentChanges":edits}})).expect("request");
        let start = std::time::Instant::now();
        let receipt = server
            .request::<lsp::request::ApplyWorkspaceEdit>(params, Duration::from_secs(60))
            .await
            .into_response()
            .expect("workspace edit");
        let elapsed = start.elapsed();
        assert!(receipt.applied, "{receipt:?}");
        assert_eq!(marker.is_file(), mixed);
        let mut bytes = 0;
        for (index, source) in sources.iter().enumerate() {
            let buffer = project
                .update(cx, |project, cx| project.open_local_buffer(source, cx))
                .await
                .expect("edited buffer");
            if trial == 0 {
                retained.push(buffer.clone());
            }
            assert_eq!(retained.get(index), Some(&buffer));
            let disk = std::fs::read_to_string(source).expect("unmodified source");
            bytes += disk.len();
            buffer.update(cx, |buffer, cx| {
                assert!(buffer.is_dirty() && !buffer.has_conflict());
                assert_eq!(buffer.text().strip_prefix('\n'), Some(disk.as_str()));
                assert!(buffer.undo(cx).is_some());
                assert_eq!(buffer.text(), disk);
                assert!(!buffer.is_dirty());
            });
        }
        eprintln!(
            "WORKSPACE_EDIT trial={trial} files={files} documents={} bytes={bytes} mixed={mixed} applied_ms={:.3}",
            sources.len(),
            elapsed.as_secs_f64() * 1000.
        );
    }
}

#[gpui::test]
async fn workspace_edit_hidden_buffers_parse_only_when_displayed(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let path = fixture.project.read_with(cx, |project, cx| {
        project
            .find_project_path(&absolute("two.rs"), cx)
            .expect("secondary source")
    });
    let response = fixture
        .apply(vec![
            edit("one.rs", 0, 1, "C"),
            edit("two.rs", 0, 4, "fn renamed() {}"),
        ])
        .await;
    assert!(response.applied, "{response:?}");
    cx.run_until_parked();
    let hidden = fixture.project.read_with(cx, |project, cx| {
        project
            .get_open_buffer(&path, cx)
            .expect("changed document retained")
    });
    hidden.read_with(cx, |buffer, _| {
        assert!(buffer.is_syntax_deferred());
        assert_eq!(buffer.text(), "fn renamed() {}\n");
        assert!(buffer.snapshot().syntax_layers().next().is_none());
    });
    assert!(
        !fixture
            .buffer
            .read_with(cx, |buffer, _| buffer.is_syntax_deferred())
    );
    let visible = fixture
        .project
        .update(cx, |project, cx| project.open_buffer(path, cx))
        .await
        .expect("user opened file");
    cx.run_until_parked();
    assert_eq!(visible, hidden);
    visible.update(cx, |buffer, cx| {
        assert!(!buffer.is_syntax_deferred());
        assert_eq!(
            buffer
                .snapshot()
                .shared_declarations(Path::new("two.rs"))
                .expect("current declarations")
                .first()
                .expect("function")
                .name,
            "renamed"
        );
        assert!(buffer.undo(cx).is_some());
        assert_eq!(buffer.text(), "keep\n");
    });
}

#[gpui::test]
async fn workspace_edit_later_document_is_pinned_while_first_target_loads(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let (paused, wait) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    fixture.fs.before_load_bytes(
        absolute("two.rs"),
        async move {
            paused.send(()).expect("first disk read");
            resume.await.expect("resume load");
        }
        .boxed(),
    );
    let future = fixture.apply(vec![
        edit("two.rs", 0, 4, "first"),
        edit("one.rs", 0, 1, "C"),
    ]);
    futures::pin_mut!(future);
    let pending = match future::select(wait, future).await {
        future::Either::Left((result, pending)) => {
            result.expect("paused");
            pending
        }
        future::Either::Right((receipt, _)) => panic!("expected a preflight read: {receipt:?}"),
    };
    fixture.buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..1, "user")], None, cx);
        buffer.finalize_last_transaction();
    });
    release.send(()).expect("release");
    let receipt = pending.await;
    assert!(!receipt.applied);
    fixture.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "user base\n");
        assert!(buffer.is_dirty() && !buffer.has_conflict());
    });
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
}

#[gpui::test]
async fn workspace_edit_ignored_resource_does_not_claim_a_conflicting_editor(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture.dirty(cx);
    fixture.buffer.update(cx, |buffer, _| buffer.set_conflict());
    let before = fixture.buffer.read_with(cx, |buffer, _| buffer.version());
    let create_if_missing =
        json!({"kind":"create","uri":uri_for("one.rs"),"options":{"ignoreIfExists":true}});
    let mut rename_if_missing = rename("one.rs", "two.rs");
    rename_if_missing["options"] = json!({"ignoreIfExists":true});
    let selected = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(absolute("two.rs"), cx)
        })
        .await
        .expect("existing destination");
    let result = fixture
        .apply(vec![
            create_if_missing,
            rename_if_missing,
            edit("two.rs", 0, 4, "edited"),
        ])
        .await;
    assert!(result.applied, "{result:?}");
    assert_eq!(
        selected.read_with(cx, |buffer, _| buffer.text()),
        "edited\n"
    );
    fixture.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.version(), before);
        assert_eq!(buffer.text(), "B base\n");
        assert!(buffer.has_conflict() && buffer.is_dirty());
    });
    let result = fixture
        .apply(vec![
            edit("two.rs", 0, 6, "changed"),
            edit("one.rs", 0, 1, "bad"),
        ])
        .await;
    assert!(!result.applied);
    assert_eq!(
        selected.read_with(cx, |buffer, _| buffer.text()),
        "edited\n"
    );
    assert_eq!(fixture.disk("one.rs").await, "A base\n");
    assert_eq!(fixture.disk("two.rs").await, "keep\n");
}
