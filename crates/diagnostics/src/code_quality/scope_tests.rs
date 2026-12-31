use super::{inspection_actions::tests::setup, *};
use gpui::TestAppContext;

#[gpui::test]
async fn code_quality_current_request_supersedes_workspace_discovery(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.scan(Scope::Workspace, cx);
            assert!(service.discovery.is_some());
            service.scan(Scope::Current, cx);
            assert!(
                service.discovery.is_none(),
                "old discovery can still enqueue files"
            );
            assert_eq!(service.active_analysis, service.current);
            service.cancel(cx);
        })
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let service = service.read(cx);
        assert!(service.pending.is_empty());
        assert_eq!(service.activity(), PanelActivity::Stopped);
    });
}

#[gpui::test]
async fn code_quality_active_file_overtakes_already_queued_background_work(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            let active = service.current.clone().expect("active source");
            let other = active.with_file_name("Other.java");
            service.running = true;
            service.pending = VecDeque::from([other.clone(), active.clone()]);
            service.enqueue(vec![active.clone()], 1, true, cx);
            assert_eq!(service.pending, VecDeque::from([active, other]));
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_checks_eligibility_before_the_file_limit(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            let active = service.current.clone().expect("active source");
            assert!(service.config(&active, cx).is_some());
            let missing = active.with_file_name("Deleted.java");
            service.running = true;
            service.enqueue(vec![missing, active.clone()], 1, false, cx);
            assert_eq!(service.pending, VecDeque::from([active]));
            assert_eq!(service.skipped, 1);
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_split_editors_share_one_check(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    cx.update_workspace(|workspace, window, cx| {
        workspace.split_and_clone(
            workspace.active_pane().clone(),
            workspace::SplitDirection::Right,
            window,
            cx,
        )
    })
    .await
    .expect("second view");
    cx.run_until_parked();
    assert_eq!(
        cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count()),
        2
    );
    cx.read(|cx| assert_eq!(service.read(cx).tracked.len(), 1));
}

#[gpui::test]
async fn code_quality_new_request_retires_the_old_manual_queue(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let path = cx.buffer_lsp_url.to_file_path().expect("document");
    let sibling = path.with_file_name("Other.java");
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().clone());
    fs.as_fake().insert_file(sibling.clone(), vec![]).await;
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Workspace, cx);
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            assert!(service.pending.contains(&sibling));
            service.scan(Scope::Current, cx);
            assert_eq!(service.pending, VecDeque::from([path]));
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_stopped_scan_cannot_be_completed_by_a_background_result(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.scan(Scope::Workspace, cx);
            service.cancel(cx);
            let path = service.current.clone().expect("current");
            service.results.insert(path, FileResult::default());
            service.next(cx);
            assert_eq!(service.activity(), PanelActivity::Stopped);
        })
    });
}

#[test]
fn code_quality_run_credits_only_its_own_reports() {
    let path = PathBuf::from("lib.java");
    let mut run = scope::Run::new(17, Scope::Current, false);
    run.plan(std::slice::from_ref(&path), &Default::default(), 0);
    let report = FileResult {
        stamp: 5,
        ..Default::default()
    };
    run.start(&path, 5, (project::ProjectEntryId::MIN, 1));
    run.finish(&path, 4, Some(&report), false);
    assert_eq!(run.activity(), PanelActivity::Running);
    assert!(!run.includes(&path, 4));
    assert!(!run.includes(&path, 5));
    run.finish(&path, 5, Some(&report), false);
    assert!(run.includes(&path, 5));
    assert_eq!(run.activity(), PanelActivity::Completed);
    run.invalidate(Path::new("other.java"));
    assert_eq!(run.activity(), PanelActivity::Completed);
    run.invalidate(&path);
    run.invalidate(&path);
    assert_eq!(run.activity(), PanelActivity::Incomplete);
    assert!(!run.includes(&path, 5));
    run.finish(&path, 5, Some(&report), false);
    assert_eq!(run.activity(), PanelActivity::Incomplete);
    for (degraded, omitted, failure, expected) in [
        (false, 0, false, PanelActivity::Completed),
        (true, 0, false, PanelActivity::Incomplete),
        (false, 3, false, PanelActivity::Incomplete),
        (false, 0, true, PanelActivity::Failed),
    ] {
        let mut report = FileResult {
            stamp: 8,
            ..Default::default()
        };
        report.degraded = degraded.then(|| "partial".into());
        let mut run = scope::Run::new(18, Scope::Workspace, false);
        run.plan(std::slice::from_ref(&path), &Default::default(), omitted);
        run.start(&path, 8, (project::ProjectEntryId::MIN, 1));
        run.finish(&path, 8, Some(&report), failure);
        assert_eq!(run.activity(), expected);
        assert_eq!(run.includes(&path, 8), !failure);
        run.stop();
        run.finish(&path, 8, Some(&report), false);
        assert_eq!(run.activity(), PanelActivity::Stopped);
    }
}

#[gpui::test]
async fn code_quality_visible_projection_uses_the_active_split_and_excludes_folds(
    cx: &mut TestAppContext,
) {
    use text::Point;
    let (mut cx, service) = setup(cx).await;
    let path = cx.buffer_lsp_url.to_file_path().expect("document");
    cx.set_state(&format!("ˇ😀start\n{}end", "foldable\n".repeat(180)));
    cx.update_editor(|editor, window, cx| {
        editor.fold_ranges(vec![Point::new(0, 4)..Point::new(4, 2)], false, window, cx);
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Visible, cx);
            let run = service.run.as_ref().expect("visible scope");
            assert_eq!(run.limitation, None);
            assert_eq!(service.pending, VecDeque::from([path.clone()]));
            assert!(run.shows(&path, [0, 0, 0, 2]));
            assert!(!run.shows(&path, [0, 2, 0, 5]), "UTF-16 start of fold");
            assert!(!run.shows(&path, [2, 0, 2, 1]));
            assert!(!run.shows(&path, [2, 0, 4, 2]), "end is exclusive");
            assert!(run.shows(&path, [3, 1, 4, 3]));
            assert!(run.shows(&path, [4, 2, 4, 2]));
            assert!(!run.shows(&path, [180, 0, 180, 1]));
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_change_discovery_covers_staged_unstaged_new_and_unsaved_only(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    let path = cx.buffer_lsp_url.to_file_path().expect("document");
    let root = editor::test::editor_lsp_test_context::EditorLspTestContext::root_path();
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().clone());
    let fs = fs.as_fake();
    fs.insert_tree(
        root.join("src").as_path(),
        serde_json::json!({
            "staged.py":"first\nsecond\nthird\n",
            "unstaged.py":"new\n", "created.py":"added\n", "same.py":"unchanged\n",
            "target":{"generated.py":"build output"}, "unsuitable.txt":"no analyzer",
        }),
    )
    .await;
    let baseline = [
        ("dir/file.java", String::new()),
        ("src/staged.py", "first\noriginal\nthird\n".into()),
        ("src/unstaged.py", "original\n".into()),
        ("src/same.py", "unchanged\n".into()),
        ("src/deleted.py", "gone\n".into()),
    ];
    let mut staged = baseline.clone();
    staged[1].1 = "first\nsecond\nthird\n".into();
    fs.set_head_and_index_for_repo(&root.join(".git"), &baseline);
    fs.set_index_for_repo(&root.join(".git"), &staged);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Changes, cx);
        })
    });
    cx.run_until_parked();
    let staged = root.join("src/staged.py");
    let (buffer, project) = cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            assert_eq!(
                service.pending.iter().cloned().collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    path.clone(),
                    staged.clone(),
                    root.join("src/unstaged.py"),
                    root.join("src/created.py")
                ])
            );
            assert_eq!(
                service.tracked.len(),
                1,
                "a worktree walk must not open editors"
            );
            let project = service.project.clone();
            let buffer = project.update(cx, |project, cx| {
                project.open_local_buffer(staged.clone(), cx)
            });
            (buffer, project)
        })
    });
    let buffer = buffer.await.expect("staged file");
    let check = cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            let source = scope::Source::capture(service, &staged, cx).expect("source");
            let snapshot = buffer.read(cx).text_snapshot();
            let stamp = service.sequence;
            service.active_analysis = Some(staged.clone());
            service
                .run
                .as_mut()
                .expect("run")
                .start(&staged, stamp, source.identity());
            let staged = staged.clone();
            cx.spawn(async move |this, cx| {
                QualityService::project_changes(
                    &this, &buffer, &staged, stamp, &source, &snapshot, cx,
                )
                .await
            })
        })
    });
    check.await.expect("project Git hunk");
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            let scope = service.run.as_ref().expect("run");
            assert!(!scope.shows(&staged, [0, 0, 0, 3]));
            assert!(scope.shows(&staged, [1, 0, 1, 6]));
            assert!(!scope.shows(&staged, [2, 0, 2, 1]));
            assert_eq!(project.read(cx).repositories(cx).len(), 1);
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_incomplete_java_model_limits_impact_to_the_initiating_file(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Affected, cx);
            let path = service.current.clone().expect("current");
            assert_eq!(service.pending, VecDeque::from([path.clone()]));
            let run = service.run.as_mut().expect("Java scope");
            assert!(run.limitation.is_some());
            run.start(&path, 1, (project::ProjectEntryId::MIN, 1));
            let result = FileResult {
                stamp: 1,
                ..Default::default()
            };
            run.finish(&path, 1, Some(&result), false);
            assert_eq!(run.activity(), PanelActivity::Incomplete);
            service.cancel(cx);
        })
    });
}

async fn real_inspections<'a>(
    root: &Path,
    limit: u32,
    cx: &'a mut TestAppContext,
) -> (
    Entity<QualityService>,
    Entity<Workspace>,
    &'a mut gpui::VisualTestContext,
) {
    use project::trusted_worktrees::{self, PathTrust};
    use std::cell::Cell;
    cx.executor().allow_parking();
    let captured = Rc::new(Cell::new(None));
    cx.update({
        let captured = captured.clone();
        move |cx| {
            let mut settings = SettingsStore::test(cx);
            settings
                .set_user_settings(
                    &serde_json::json!({
                        "file_scan_depth":0,
                        "code_quality":{
                            "enabled":true, "automatic":false, "max_files":limit,
                            "rules":{"java:S5786":{"enabled":true}, "java:S2699":{"enabled":true}}
                        }
                    })
                    .to_string(),
                    cx,
                )
                .result()
                .expect("inspection settings");
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
            cx.observe_new(move |_: &mut QualityService, _, cx| captured.set(Some(cx.entity())))
                .detach();
        }
    });
    let fs = project::RealFs::new(None, cx.executor());
    let project = Project::test_with_worktree_trust(fs, [root], cx).await;
    cx.update(|cx| {
        let project = project.read(cx);
        let tree = project
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .id();
        let store = project.worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
    });
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    cx.run_until_parked();
    (captured.take().expect("inspection service"), workspace, cx)
}

async fn inspect_until_idle(service: &Entity<QualityService>, cx: &mut gpui::VisualTestContext) {
    wait_for_completion(service, cx).await;
    service.read_with(&*cx, |service, _| assert_eq!(service.last_error, None));
}

async fn wait_for_completion(service: &Entity<QualityService>, cx: &mut gpui::VisualTestContext) {
    use futures_lite::{StreamExt as _, future};
    let mut changes = cx.notifications(service);
    let timeout = cx.executor().timer(Duration::from_secs(90));
    future::race(
        async {
            while service.read_with(&*cx, |service, _| {
                service.activity() == PanelActivity::Running
            }) {
                changes.next().await.expect("quality service was dropped");
            }
        },
        async {
            timeout.await;
            panic!("inspection run did not finish within the engine timeout");
        },
    )
    .await;
    service.read_with(&*cx, |service, _| {
        assert!(!service.running && service.pending.is_empty() && service.discovery.is_none());
    });
}

#[gpui::test]
#[ignore = "requires a local, verified Code Quality runtime"]
async fn code_quality_real_retry_keeps_successful_files_and_checks_unsaved_correction(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().expect("scratch");
    let root = directory.path().canonicalize().expect("real path");
    let clean = root.join("good.py");
    let bad = root.join("broken.py");
    let invalid = "def broken(:\n";
    std::fs::write(&clean, "print('fine')\n").expect("valid source");
    std::fs::write(&bad, invalid).expect("invalid source");
    let (service, workspace, cx) = real_inspections(&root, 10, cx).await;
    let location = service.read_with(&*cx, |service, cx| {
        service
            .project
            .read(cx)
            .find_project_path(&bad, cx)
            .expect("input")
    });
    let editor = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(location, None, true, window, cx)
        })
        .await
        .expect("open")
        .downcast::<Editor>()
        .expect("editor");
    cx.run_until_parked();
    service.update(cx, |service, cx| service.scan(Scope::Workspace, cx));
    wait_for_completion(&service, cx).await;
    let (id, start, success) = service.read_with(&*cx, |service, _| {
        let run = service.run.as_ref().expect("workspace run");
        assert_eq!(run.activity(), PanelActivity::Failed);
        assert_eq!(run.failed_paths().collect::<Vec<_>>(), vec![bad.as_path()]);
        let success = service.results.get(&clean).expect("clean file").stamp;
        assert!(run.includes(&clean, success));
        (run.id, service.sequence, success)
    });
    let buffer = editor.read_with(&*cx, |editor, cx| {
        editor.buffer().read(cx).as_singleton().expect("document")
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..invalid.len(), "print('fixed')\n")], None, cx);
    });
    cx.run_until_parked();
    service.update(cx, |service, cx| {
        service.retry_failed(id, cx);
        service.retry_failed(id, cx);
    });
    inspect_until_idle(&service, cx).await;
    service.update(cx, |service, cx| {
        let run = service.run.as_ref().expect("retry");
        assert_ne!(run.id, id);
        assert_eq!(service.sequence, start + 1);
        assert_eq!(run.activity(), PanelActivity::Completed);
        assert_eq!(run.failed_paths().count(), 0);
        assert!(run.includes(&clean, success));
        assert_eq!(
            service.results.get(&clean).expect("retained").stamp,
            success
        );
        let corrected = service.results.get(&bad).expect("retried");
        assert!(corrected.matches(&buffer, cx) && corrected.unsaved);
        assert!(run.includes(&bad, corrected.stamp));
        assert_eq!(std::fs::read_to_string(&bad).expect("disk source"), invalid);
        service.cancel(cx);
    });
}

#[gpui::test]
async fn code_quality_retry_does_not_follow_a_replacement_with_the_same_entry_id(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    let path = cx
        .buffer_lsp_url
        .to_file_path()
        .expect("document")
        .with_file_name("changed.py");
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().as_fake());
    fs.insert_file(&path, b"value = 1".to_vec()).await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    let original = cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            scope::Source::capture(service, &path, cx)
                .expect("original")
                .identity()
        })
    });
    fs.insert_file(&path, b"value = 2".to_vec()).await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            let current = scope::Source::capture(service, &path, cx)
                .expect("replacement")
                .identity();
            assert_ne!(current.1, original.1);
            // FakeFs can allocate a fresh id. Model the path-based id reuse in
            // LocalSnapshot::reused_entry_id with the actual two file inodes.
            let previous = (current.0, original.1);
            assert_eq!(previous.0, current.0);
            let mut run = scope::Run::new(service.request_id, Scope::Workspace, false);
            run.plan(std::slice::from_ref(&path), &Default::default(), 0);
            run.start(&path, 1, previous);
            run.finish(&path, 1, None, true);
            service.run = Some(run);
            let before = service.sequence;
            service.retry_failed(service.request_id, cx);
            assert_eq!(service.sequence, before, "a replacement was submitted");
            assert_eq!(service.activity(), PanelActivity::Incomplete);
        })
    });
}

#[gpui::test]
async fn code_quality_retry_of_undone_memory_changes_does_not_start_analyzer(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    let path = cx.buffer_lsp_url.to_file_path().expect("document");
    let root = editor::test::editor_lsp_test_context::EditorLspTestContext::root_path();
    let project = cx.read(|cx| service.read(cx).project.clone());
    let fs = cx.read(|cx| project.read(cx).fs().as_fake());
    let buffer = cx
        .update_editor(|editor, _, cx| editor.buffer().read(cx).as_singleton().expect("document"));
    project
        .update(&mut cx.cx.cx, |project, cx| project.save_buffer(buffer, cx))
        .await
        .expect("save the baseline");
    fs.set_head_and_index_for_repo(&root.join(".git"), &[("dir/file.java", cx.buffer_text())]);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update_buffer(|buffer, cx| {
        assert!(!buffer.is_dirty());
        buffer.finalize_last_transaction();
        buffer.edit([(0..0, " ")], None, cx);
        assert!(buffer.is_dirty());
    });
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            let source = scope::Source::capture(service, &path, cx).expect("source");
            let mut run = scope::Run::new(service.request_id, Scope::Changes, false);
            run.plan(std::slice::from_ref(&path), &Default::default(), 0);
            run.start(&path, 1, source.identity());
            run.finish(&path, 1, None, true);
            service.run = Some(run);
        })
    });
    cx.update_buffer(|buffer, cx| {
        buffer.undo(cx).expect("undo");
        assert!(!buffer.is_dirty());
    });
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.timers.clear();
            let location = service.config(&path, cx).expect("source").0;
            assert!(
                project
                    .read(cx)
                    .git_store()
                    .read(cx)
                    .project_path_git_status(&location, cx)
                    .is_none()
            );
            let before = service.sequence;
            service.retry_failed(service.request_id, cx);
            assert_eq!(service.sequence, before, "the only change was undone");
            assert_eq!(service.activity(), PanelActivity::Incomplete);
        })
    });
}

#[gpui::test]
async fn code_quality_retry_rejects_new_identity_and_late_requests(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            let path = service.current.clone().expect("source");
            let request = service.request_id;
            let mut run = scope::Run::new(request, Scope::Workspace, false);
            run.plan(std::slice::from_ref(&path), &Default::default(), 0);
            run.start(&path, 1, (project::ProjectEntryId::MAX, 1));
            run.finish(&path, 1, None, true);
            service.run = Some(run);
            let before = service.sequence;
            service.retry_failed(request + 1, cx);
            assert_eq!(service.request_id, request);
            assert_eq!(service.activity(), PanelActivity::Failed);
            service.retry_failed(request, cx);
            assert_eq!(service.sequence, before);
            assert_eq!(service.activity(), PanelActivity::Incomplete);
            assert_eq!(service.skipped, 1);
            assert!(!service.running && service.pending.is_empty());
        })
    });
}

#[gpui::test]
#[ignore = "requires the offline Spring Guides checkout, JDK 8, Maven cache and local analyzer"]
async fn code_quality_real_affected_modules_include_unopened_consumers(cx: &mut TestAppContext) {
    use project::java_project::JavaSemanticState;
    use project::spring::fixture::{APPLICATION, SERVICE, recorded_jdt, selected_path};
    let root = selected_path("LUMA_TEST_SPRING_ROOT").expect("Spring Guides");
    let sdk = selected_path("JAVA_8_HOME").expect("fixture JDK");
    let (service, workspace, cx) = real_inspections(&root, 500, cx).await;
    let project = service.read_with(&*cx, |service, _| service.project.clone());
    let tree = project.read_with(&*cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .id()
    });
    let _peer = cx
        .update(|_, cx| recorded_jdt(&root, &root, &sdk, &project, tree, cx))
        .expect("recorded Maven import");
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let primary = root.join(SERVICE);
    let downstream = root.join(APPLICATION);
    let location = project.read_with(&*cx, |project, cx| {
        assert!(matches!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        ));
        project
            .find_project_path(&primary, cx)
            .expect("library source")
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(location, None, true, window, cx)
        })
        .await
        .expect("open library");
    cx.run_until_parked();
    let start = service.update(cx, |service, cx| {
        assert_eq!(service.current.as_ref(), Some(&primary));
        assert_eq!(service.tracked.len(), 1);
        assert!(service.results.is_empty());
        let start = service.sequence;
        service.scan(Scope::Affected, cx);
        start
    });
    inspect_until_idle(&service, cx).await;
    service.read_with(&*cx, |service, cx| {
        let run = service.run.as_ref().expect("dependency scope");
        eprintln!(
            "JAVA_IMPACT {} reports={} issues={} tracked={}",
            run.description(),
            service.results.len(),
            service.results.issue_count,
            service.tracked.len()
        );
        assert_eq!(service.sequence - start, 5);
        assert_eq!(service.results.len(), 5);
        assert_eq!(service.tracked.len(), 1);
        assert!(service.results.contains_key(&downstream));
        assert!(service.results.contains_key(&primary));
        assert_eq!(run.activity(), PanelActivity::Completed);
        let mut findings = Vec::new();
        for (path, report) in service.results.iter() {
            assert!(run.includes(path, report.stamp));
            assert!(report.source_current(service, path, cx));
            assert!(report.degraded.is_none());
            for issue in &report.issues {
                assert_eq!(issue.rule, "java:S5786");
                assert!(is_test_file(&root, path));
                findings.push(issue.range[0] + 1);
            }
        }
        findings.sort_unstable();
        assert_eq!(findings, [12, 13, 18, 19]);
    });
    let location = project.read_with(&*cx, |project, cx| {
        project
            .find_project_path(&downstream, cx)
            .expect("application")
    });
    let editor = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(location, None, true, window, cx)
        })
        .await
        .expect("open inspected file")
        .downcast::<Editor>()
        .expect("editor");
    inspect_until_idle(&service, cx).await;
    service.update(cx, |service, cx| {
        let buffer = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("document");
        let result = service
            .results
            .get(&downstream)
            .expect("verified cached report");
        assert!(result.matches(&buffer, cx));
        assert_eq!(
            service.sequence - start,
            5,
            "a verified reopening is not a sixth dispatch"
        );
        service.scan(Scope::Affected, cx);
    });
    inspect_until_idle(&service, cx).await;
    service.read_with(&*cx, |service, _| {
        let run = service.run.as_ref().expect("reverse direction");
        let latest = service
            .results
            .iter()
            .filter(|(path, file)| run.includes(path, file.stamp))
            .collect::<Vec<_>>();
        assert_eq!(latest.len(), 2);
        assert!(
            latest
                .iter()
                .all(|(path, _)| path.starts_with(root.join("application")))
        );
        assert_eq!(
            service.results.len(),
            5,
            "history is independent from the latest scope"
        );
        assert_eq!(run.activity(), PanelActivity::Completed);
    });
    let producer = project.read_with(&*cx, |project, cx| {
        let location = project
            .find_project_path(&primary, cx)
            .expect("library file");
        project.get_open_buffer(&location, cx).expect("producer")
    });
    let before = service.read_with(&*cx, |service, _| service.sequence);
    producer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, " ")], None, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    service.update(cx, |service, cx| {
        assert_eq!(service.sequence, before, "automatic checks still disabled");
        assert!(
            !service.results.contains_key(&downstream),
            "consumer invalidated without running an analyzer"
        );
        service.scan(Scope::Current, cx);
    });
    inspect_until_idle(&service, cx).await;
    service.update(cx, |service, cx| {
        assert!(service.results.contains_key(&downstream));
        service.cancel(cx);
        assert!(service.results.contains_key(&downstream));
    });
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    cx.run_until_parked();
    service.update(cx, |service, cx| {
        assert!(
            service.results.is_empty(),
            "a new import retires the old reports"
        );
        assert_ne!(service.activity(), PanelActivity::Completed);
        service.cancel(cx);
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.update(|_, cx| {
        use gpui::UpdateGlobal as _;
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project
                    .code_quality
                    .get_or_insert_default()
                    .automatic = Some(true);
            })
        });
    });
    cx.run_until_parked();
    // Observe scheduling independently of the native worker's startup time.
    service.update(cx, |service, _| {
        service.running = true;
        service.pending.clear();
        service.timers.clear();
    });
    for (needle, change, count) in [("return this.", " ", 1), ("message()", "new", 5)] {
        producer.update(cx, |buffer, cx| {
            let location = buffer.text().find(needle).expect("Spring service marker");
            buffer.edit([(location..location, change)], None, cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(751));
        cx.run_until_parked();
        service.update(cx, |service, _| {
            eprintln!(
                "JAVA_AUTOMATIC expected={count} queued={}",
                service.pending.len()
            );
            assert_eq!(service.pending.len(), count);
            assert!(service.pending.contains(&primary));
            assert_eq!(service.pending.contains(&downstream), count > 1);
            service.pending.clear();
        });
    }
    service.update(cx, QualityService::cancel);
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the fixed Luma + IntelliJ platform source snapshot and offline analyzer"]
async fn benchmark_local_inspection_scope(cx: &mut TestAppContext) {
    use std::time::Instant;
    let root = PathBuf::from(std::env::var_os("LUMA_VALUE_FLOW_CORPUS").expect("offline corpus"));
    assert!(root.is_absolute() && root.ends_with("luma-native-fixtures/corpus"));
    assert_eq!(root.canonicalize().expect("real files"), root);
    let selected =
        root.join("intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java");
    assert!(selected.is_file() && root.join("crates/editor/src/editor_tests.rs").is_file());
    let initial = Instant::now();
    let (service, workspace, cx) = real_inspections(&root, 8, cx).await;
    let visible = service.read_with(&*cx, |service, cx| {
        service
            .project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .snapshot()
            .visible_file_count()
    });
    assert_eq!(visible, 16212);
    let scanned = initial.elapsed();
    let location = service.read_with(&*cx, |service, cx| {
        service
            .project
            .read(cx)
            .find_project_path(&selected, cx)
            .expect("PSI interface")
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(location, None, true, window, cx)
        })
        .await
        .expect("open PsiElement.java");
    cx.run_until_parked();
    eprintln!(
        "INSPECTION_TREE files={visible} setup_ms={}",
        scanned.as_millis()
    );
    let java_files = 13264;
    for round in 0..7 {
        let start = Instant::now();
        let files = service
            .read_with(&*cx, |service, cx| {
                service.find_files(&Scope::Workspace, true, None, false, cx)
            })
            .await;
        let found = start.elapsed();
        let eligible = files.candidates.len() + files.omitted;
        assert_eq!(eligible, java_files);
        assert!(files.limitation.is_none());
        assert_eq!(files.candidates.len(), 8);
        assert!(
            files
                .candidates
                .iter()
                .any(|candidate| candidate.path == selected)
        );
        eprintln!(
            "INSPECTION_DISCOVERY round={round} visible={visible} eligible={eligible} discovery_us={}",
            found.as_micros()
        );
    }
    let start = Instant::now();
    let sequence = service.update(cx, |service, cx| {
        let start = service.sequence;
        service.scan_files(Scope::Workspace, true, cx);
        start
    });
    inspect_until_idle(&service, cx).await;
    let elapsed = start.elapsed();
    service.update(cx, |service, cx| {
        let run = service.run.as_ref().expect("latest run");
        assert_eq!(run.activity(), PanelActivity::Incomplete);
        assert_eq!(service.sequence - sequence, 8);
        assert_eq!(service.results.len(), 8);
        assert_eq!(service.tracked.len(), 1);
        assert_eq!(run.omitted + 8, java_files);
        assert!(
            service
                .results
                .get(&selected)
                .is_some_and(|report| report.stamp == sequence + 1)
        );
        for (path, report) in service.results.iter() {
            assert!(report.source_current(service, path, cx));
            assert!(run.includes(path, report.stamp));
            let digest = ring::digest::digest(
                &ring::digest::SHA256,
                &std::fs::read(path).expect("unchanged source"),
            );
            assert_eq!(report.digest.expect("input").as_ref(), digest.as_ref());
        }
        eprintln!(
            "INSPECTION_ENGINE checked={} reports={} issues={} limited={} skipped={} elapsed_ms={}",
            service.sequence - sequence,
            service.results.len(),
            service.results.issue_count,
            service.results.degraded_files,
            run.omitted,
            elapsed.as_millis()
        );
        service.scan(Scope::Current, cx);
    });
    inspect_until_idle(&service, cx).await;
    service.update(cx, |service, cx| {
        let current = service.run.as_ref().expect("current");
        assert_eq!(
            service
                .results
                .iter()
                .filter(|(path, result)| current.includes(path, result.stamp))
                .count(),
            1
        );
        assert_eq!(service.results.len(), 8);
        service.cancel(cx);
    });
    cx.update(|_, cx| {
        use gpui::UpdateGlobal as _;
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project
                    .code_quality
                    .get_or_insert_default()
                    .max_files = Some(500);
            });
        });
    });
    cx.run_until_parked();
    let packages = [
        ("execution/src/com/intellij/execution/target", 17),
        ("execution-impl/src/com/intellij/execution/target", 4),
        ("wsl-impl/src/com/intellij/execution/wsl/target", 1),
    ];
    let start = Instant::now();
    let mut total = 0;
    for (directory, count) in packages {
        let package = root.join("intellij-community/platform").join(directory);
        service.update(cx, |service, cx| {
            service.scan_files(Scope::Directory(package.clone()), true, cx)
        });
        inspect_until_idle(&service, cx).await;
        total += count;
        service.read_with(&*cx, |service, cx| {
            let run = service.run.as_ref().expect("target package");
            assert_eq!(run.omitted, 0);
            assert_eq!(service.results.len(), total);
            let mut observed = 0;
            for (path, report) in service.results.iter() {
                assert_eq!(run.includes(path, report.stamp), path.starts_with(&package));
                if !path.starts_with(&package) {
                    continue;
                }
                observed += 1;
                assert!(report.source_current(service, path, cx));
                assert_report_text(path, report);
            }
            assert_eq!(observed, count);
        });
    }
    service.update(cx, |service, cx| {
        assert_eq!(service.results.len(), 22);
        assert!(service.results.contains_key(&root.join(
            "intellij-community/platform/execution/src/com/intellij/execution/target/TargetPlatform.java"
        )));
        assert_eq!(service.tracked.len(), 1);
        eprintln!(
            "INSPECTION_PACKAGE reports={} issues={} limited={} skipped=0 elapsed_ms={}",
            service.results.len(),
            service.results.issue_count,
            service.results.degraded_files,
            start.elapsed().as_millis()
        );
        service.cancel(cx);
    });
}

#[cfg(unix)]
fn assert_report_text(path: &Path, report: &FileResult) {
    let digest = ring::digest::digest(&ring::digest::SHA256, &std::fs::read(path).expect("source"));
    assert_eq!(
        report.digest.expect("verified input").as_ref(),
        digest.as_ref()
    );
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "runs the offline analyzer on all Java documents in the fixed Luma and IntelliJ source snapshot"]
async fn benchmark_all_local_inspection_sources(cx: &mut TestAppContext) {
    use futures_lite::{StreamExt as _, future};
    use std::time::Instant;
    let root = PathBuf::from(std::env::var_os("LUMA_VALUE_FLOW_CORPUS").expect("offline corpus"));
    assert!(root.is_absolute() && root.ends_with("luma-native-fixtures/corpus"));
    assert_eq!(root.canonicalize().expect("real snapshot"), root);
    let (service, _workspace, cx) = real_inspections(&root, 5000, cx).await;
    let groups = service.read_with(&*cx, |service, cx| {
        let mut groups = BTreeMap::<PathBuf, Vec<PathBuf>>::new();
        let owner = service
            .project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root");
        let tree = owner.read(cx).snapshot();
        assert_eq!(tree.visible_file_count(), 16212);
        for entry in tree
            .files(false, 0)
            .filter(|entry| entry.path.extension() == Some("java"))
        {
            let path = entry.path.as_std_path();
            let depth = if path.starts_with("intellij-community/platform") {
                3
            } else {
                1
            };
            let folder: PathBuf = path.iter().take(depth).collect();
            groups
                .entry(root.join(folder))
                .or_default()
                .push(root.join(path));
        }
        assert_eq!(groups.values().map(Vec::len).sum::<usize>(), 13264);
        groups
    });
    let start = Instant::now();
    let mut attempted = 0;
    let mut failed = 0;
    for (index, (directory, expected)) in groups.into_iter().enumerate() {
        let mut changes = cx.notifications(&service);
        let before = service.update(cx, |service, cx| {
            assert!(expected.len() <= service.analysis_limit());
            let before = service.sequence;
            service.scan_files(Scope::Directory(directory), true, cx);
            before
        });
        let mut progress = before;
        // A module can take minutes. Bound waits by forward progress rather
        // than imposing the timeout for one engine request on a whole module.
        while service.read_with(&*cx, |service, _| {
            service.activity() == PanelActivity::Running
        }) {
            let timeout = cx.executor().timer(Duration::from_secs(90));
            future::race(
                async { changes.next().await.expect("service released") },
                async {
                    timeout.await;
                    panic!("no inspection progress within the engine timeout");
                },
            )
            .await;
            let sequence = service.read_with(&*cx, |service, _| service.sequence);
            if sequence >= progress + 250 {
                eprintln!(
                    "INSPECTION_PROGRESS group={index} dispatched={} elapsed_ms={}",
                    sequence - before,
                    start.elapsed().as_millis()
                );
                progress = sequence;
            }
        }
        service.read_with(&*cx, |service, cx| {
            let run = service.run.as_ref().expect("manual run");
            assert_eq!(run.omitted, 0);
            assert_eq!((service.sequence - before) as usize, expected.len());
            assert!(service.tracked.is_empty());
            let mut reported = 0;
            let unavailable = run.failed_paths().collect::<BTreeSet<_>>();
            for path in &expected {
                if let Some(report) = service.results.get(path) {
                    assert!(run.includes(path, report.stamp));
                    assert!(report.source_current(service, path, cx));
                    assert_report_text(path, report);
                    reported += 1;
                } else {
                    assert!(unavailable.contains(path.as_path()));
                    let relative = path.strip_prefix(&root).expect("fixed corpus");
                    eprintln!("INSPECTION_UNAVAILABLE group={index} file={}", relative.display());
                }
            }
            assert_eq!(unavailable.len(), service.failures);
            assert_eq!(reported + service.failures, expected.len());
            if service.failures > 0 {
                assert_eq!(run.activity(), PanelActivity::Failed);
            }
            failed += service.failures;
            attempted += expected.len();
            assert_eq!(service.results.len() + failed, attempted);
            eprintln!(
                "INSPECTION_GROUP index={index} files={} checked={reported} failed={} cumulative={attempted} elapsed_ms={}",
                expected.len(),
                service.failures,
                start.elapsed().as_millis()
            );
        });
    }
    service.update(cx, |service, cx| {
        eprintln!(
            "INSPECTION_ALL attempted={attempted} reports={} failed={failed} findings={} limited={} elapsed_ms={}",
            service.results.len(),
            service.results.issue_count,
            service.results.degraded_files,
            start.elapsed().as_millis()
        );
        assert_eq!(attempted, 13264);
        assert_eq!(service.results.len() + failed, attempted);
        service.cancel(cx);
    });
}

#[gpui::test]
async fn code_quality_changed_discovery_does_not_claim_a_replacement_at_the_same_path(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    let path = cx
        .buffer_lsp_url
        .to_file_path()
        .expect("document")
        .with_file_name("changed.py");
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().as_fake());
    fs.insert_file(&path, b"value = 1".to_vec()).await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    let scope = Scope::Directory(path.clone());
    let files = cx
        .read(|cx| service.read(cx).find_files(&scope, false, None, false, cx))
        .await;
    assert_eq!(files.candidates.len(), 1);
    fs.insert_file(&path, b"value = 2000".to_vec()).await;
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.run = Some(scope::Run::new(service.request_id, scope, false));
            service.enqueue_discovered(files, 1, true, cx);
            assert!(service.pending.is_empty(), "input changed after discovery");
            let run = service.run.as_ref().expect("scan");
            assert_eq!(run.omitted, 1);
            assert_eq!(run.activity(), PanelActivity::Incomplete);
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_git_head_change_retires_the_report_and_running_inputs(
    cx: &mut TestAppContext,
) {
    let (mut cx, service) = setup(cx).await;
    let path = cx.buffer_lsp_url.to_file_path().expect("document");
    let root = editor::test::editor_lsp_test_context::EditorLspTestContext::root_path();
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().as_fake());
    fs.set_branch_name(&root.join(".git"), Some("first"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            let source = scope::Source::capture(service, &path, cx);
            assert!(source.is_some());
            service.results.insert(
                path.clone(),
                FileResult {
                    stamp: service.sequence,
                    source,
                    ..Default::default()
                },
            );
            service.running = true;
            service.scan(Scope::Current, cx);
            assert!(service.pending.contains(&path));
        })
    });
    fs.set_branch_name(&root.join(".git"), Some("second"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            assert!(!service.results.contains_key(&path));
            assert!(!service.pending.contains(&path));
            assert!(!service.running);
            assert_ne!(service.activity(), PanelActivity::Completed);
            service.cancel(cx);
        })
    });
}

#[gpui::test]
async fn code_quality_distinguishes_java_target_package_from_maven_output(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let root = editor::test::editor_lsp_test_context::EditorLspTestContext::root_path();
    let folder = root.join("platform/execution");
    let fs = cx.read(|cx| service.read(cx).project.read(cx).fs().as_fake());
    fs.insert_tree(&folder, serde_json::json!({
        "src":{"com":{"example":{"execution":{"target":{"TargetPlatform.java":"", "local":{"LocalTarget.java":""}, "tool.py":""}}}}},
        "target":{"classes":{"Generated.java":""}, "generated-sources":{"src":{"com":{"example":{"TargetPlatform.java":""}}}}}
    })).await;
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Directory(folder.clone()), cx);
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            let package = folder.join("src/com/example/execution/target");
            assert_eq!(
                service.pending.iter().cloned().collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    package.join("TargetPlatform.java"),
                    package.join("local/LocalTarget.java")
                ])
            );
            service.cancel(cx);
        })
    });
    cx.update(|_, cx| {
        use gpui::UpdateGlobal as _;
        let location = service
            .read(cx)
            .project
            .read(cx)
            .find_project_path(&folder, cx)
            .expect("source folder");
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project
                    .code_quality
                    .get_or_insert_default()
                    .exclude = Some(vec!["**/target/**".into()]);
            });
            store
                .set_local_settings(
                    location.worktree_id,
                    settings::LocalSettingsPath::InWorktree(location.path),
                    settings::LocalSettingsKind::Settings,
                    Some(r#"{"code_quality":{"exclude":["**/other/**"]}}"#),
                    cx,
                )
                .expect("additional exclusions");
        });
    });
    cx.run_until_parked();
    let discovered = cx
        .read(|cx| {
            assert!(
                service
                    .read(cx)
                    .config(
                        &folder.join("src/com/example/execution/target/TargetPlatform.java"),
                        cx
                    )
                    .is_none()
            );
            service
                .read(cx)
                .find_files(&Scope::Directory(folder), false, None, false, cx)
        })
        .await;
    assert!(
        discovered.candidates.is_empty(),
        "explicit settings take precedence over package layout"
    );
}

#[gpui::test]
async fn code_quality_explicit_scan_resolves_unloaded_sources_only_inside_the_request(
    cx: &mut TestAppContext,
) {
    use std::cell::Cell;
    let captured = Rc::new(Cell::new(None));
    cx.update({
        let captured = captured.clone();
        move |cx| {
            let mut settings = SettingsStore::test(cx);
            settings
                .set_user_settings(
                    r#"{
                "file_scan_depth": 2,
                "private_files": ["**/private"],
                "code_quality": {"enabled":true, "automatic":false, "exclude":["app/excluded/**"]}
            }"#,
                    cx,
                )
                .result()
                .expect("limited tree");
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
            cx.observe_new(move |_: &mut QualityService, _, cx| captured.set(Some(cx.entity())))
                .detach();
        }
    });
    let root = Path::new(util::path!("/deferred"));
    let fs = project::FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        serde_json::json!({
            "app":{
                "src":{"org":{"sample":{"target":{"Source.java":""}}}},
                "private":{"restricted.py":""},
                "excluded":{"excluded.py":""},
                "target":{"classes":{"Artifact.java":""}},
                "node_modules":{"plugin.js":""},
                "vendor":{"dependency.py":""},
                "dist":{"output.js":""}
            },
            "peer":{"src":{"unrelated.py":""}}
        }),
    )
    .await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).next().expect("tree")
    });
    let (_multi, cx) = cx.add_window_view(|window, cx| {
        workspace::MultiWorkspace::test_new(project.clone(), window, cx)
    });
    cx.run_until_parked();
    let service = captured.take().expect("service");
    let source = root.join("app/src/org/sample/target/Source.java");
    let other = root.join("peer/src/unrelated.py");
    let loaded = |path: &Path, cx: &gpui::VisualTestContext| {
        project.read_with(cx, |project, cx| {
            let location = project.find_project_path(path, cx).expect("path");
            project.entry_for_path(&location, cx).is_some()
        })
    };
    assert!(tree.read_with(&*cx, |tree, _| tree.snapshot().deferred_scan_dir_count()) >= 2);
    assert!(!loaded(&source, cx));
    assert!(!loaded(&other, cx));
    service.update(cx, |service, cx| {
        service.scan(Scope::Workspace, cx);
        service.cancel(cx);
    });
    cx.run_until_parked();
    assert!(!loaded(&source, cx));
    assert!(!loaded(&other, cx));
    service.update(cx, |service, cx| {
        service.running = true;
        service.scan(Scope::Directory(root.join("app")), cx);
    });
    cx.run_until_parked();
    assert!(loaded(&source, cx));
    assert!(!loaded(&other, cx));
    assert!(!loaded(&root.join("app/private/restricted.py"), cx));
    assert!(!loaded(&root.join("app/excluded/excluded.py"), cx));
    assert!(!loaded(&root.join("app/target/classes"), cx));
    assert!(!loaded(&root.join("app/node_modules/plugin.js"), cx));
    assert!(!loaded(&root.join("app/vendor/dependency.py"), cx));
    assert!(!loaded(&root.join("app/dist/output.js"), cx));
    service.update(cx, |service, cx| {
        assert_eq!(service.pending, VecDeque::from([source.clone()]));
        assert!(
            service
                .run
                .as_ref()
                .expect("directory")
                .limitation
                .is_none()
        );
        service.scan(Scope::Workspace, cx);
    });
    cx.run_until_parked();
    service.update(cx, |service, cx| {
        assert_eq!(
            service.pending.iter().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from([source, other])
        );
        assert!(
            service
                .run
                .as_ref()
                .expect("workspace")
                .limitation
                .is_none()
        );
        assert!(service.tracked.is_empty());
        assert!(service.project.read(cx).opened_buffers(cx).is_empty());
        service.cancel(cx);
    });
}

#[gpui::test]
async fn code_quality_adding_a_worktree_retires_the_in_flight_scope(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let project = cx.read(|cx| service.read(cx).project.clone());
    let fs = cx.read(|cx| project.read(cx).fs().as_fake());
    let other = Path::new(util::path!("/other"));
    fs.insert_tree(other, serde_json::json!({"extra.py":""}))
        .await;
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            service.cancel(cx);
            service.running = true;
            service.scan(Scope::Workspace, cx);
        })
    });
    cx.update(|_, cx| project.update(cx, |project, cx| project.create_worktree(other, true, cx)))
        .await
        .expect("second root");
    cx.run_until_parked();
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            assert!(service.pending.is_empty());
            assert!(service.discovery.is_none());
            assert!(service.run.is_none());
            assert_ne!(service.activity(), PanelActivity::Completed);
            service.cancel(cx);
        })
    });
}
