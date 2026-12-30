use super::{replace::Operation, *};
use gpui::{TestAppContext, VisualTestContext};
use project::{
    FakeFs,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use settings::SettingsStore;
use util::path;
use workspace::MultiWorkspace;

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
    });
}

async fn setup(
    cx: &mut TestAppContext,
    files: serde_json::Value,
    code: &str,
) -> (VisualTestContext, Entity<Workspace>, Entity<FindDialog>) {
    init(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(path!("/sample"), files).await;
    let project = Project::test(fs, [path!("/sample").as_ref()], cx).await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        FindDialog::open(
            workspace,
            false,
            Some(OpenFindInFiles {
                query: code.to_owned(),
                ..Default::default()
            }),
            None,
            window,
            cx,
        );
    });
    let dialog = workspace
        .read_with(&cx, |workspace, cx| {
            workspace.active_modal::<FindDialog>(cx)
        })
        .expect("open search dialog");
    settle(&mut cx);
    (cx, workspace, dialog)
}

fn settle(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
}

fn replace(dialog: &Entity<FindDialog>, text: &str, cx: &mut VisualTestContext) {
    dialog.update_in(cx, |dialog, window, cx| {
        dialog.set_replace(true, window, cx);
        dialog.replacement.update(cx, |editor, cx| {
            editor.set_text(text.to_string(), window, cx)
        });
    });
    settle(cx);
}

fn run(dialog: &Entity<FindDialog>, operation: Operation, cx: &mut VisualTestContext) {
    if operation == Operation::All && dialog.read_with(cx, |dialog, _| dialog.confirming) {
        cx.dispatch_action(menu::Confirm);
    } else {
        dialog.update_in(cx, |dialog, window, cx| dialog.run(operation, window, cx));
    }
    settle(cx);
}

fn buffers(dialog: &Entity<FindDialog>, cx: &VisualTestContext) -> Vec<Entity<Buffer>> {
    dialog.read_with(cx, |dialog, _| {
        dialog
            .results
            .files
            .iter()
            .map(|file| file.buffer.clone())
            .collect()
    })
}

fn contents(files: &[Entity<Buffer>], cx: &VisualTestContext) -> Vec<String> {
    files
        .iter()
        .map(|file| file.read_with(cx, |buffer, _| buffer.text()))
        .collect()
}

#[gpui::test]
#[ignore = "set LUMA_SEARCH_FIXTURE to an isolated copy of the tracked Luma Rust sources"]
async fn benchmark_luma_find_replace(cx: &mut TestAppContext) {
    use gpui::UpdateGlobal;
    use std::{path::PathBuf, time::Instant};

    let root = PathBuf::from(std::env::var_os("LUMA_SEARCH_FIXTURE").expect("LUMA_SEARCH_FIXTURE"));
    assert!(root.is_absolute() && root.is_dir() && !root.join(".git").exists());
    cx.executor().allow_parking();
    init(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                // The isolated fixture has no .git directory to exempt it from the scan depth.
                settings.project.worktree.file_scan_depth = Some(0);
            });
        });
    });
    let start = Instant::now();
    let project = Project::test(fs::RealFs::new(None, cx.executor()), [root.as_path()], cx).await;
    let paths = project.read_with(cx, |project, cx| {
        project.languages().add(language::rust_lang());
        let tree = project.visible_worktrees(cx).next().expect("fixture");
        tree.read(cx)
            .snapshot()
            .files(false, 0)
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>()
    });
    eprintln!("scan {:?} files={}", start.elapsed(), paths.len());
    assert!(!paths.is_empty());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let replacement = "cx.notify_benchmark()";
    for query in ["fn prepare_replacements", "cx.notify()"] {
        let replace_all = query == "cx.notify()";
        let start = Instant::now();
        cx.dispatch_action(OpenFindInFiles {
            query: query.into(),
            replacement: replace_all.then(|| replacement.into()),
            mask: Some("*.rs".into()),
            case_sensitive: true,
            ..Default::default()
        });
        let dialog = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<FindDialog>(cx)
            })
            .expect("find in files");
        let mut first_result = false;
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&dialog, move |dialog, cx| {
                if !first_result && !dialog.read(cx).results.hits.is_empty() {
                    first_result = true;
                    eprintln!("first {query:?} {:?}", start.elapsed());
                }
            })
        });
        settle(&mut cx);
        cx.condition(&dialog, |dialog, _| {
            !matches!(dialog.phase, Phase::Waiting | Phase::Scanning)
        })
        .await;
        let elapsed = start.elapsed();
        dialog.read_with(&cx, |dialog, _| {
            assert!(dialog.phase == Phase::Ready, "{:?}", dialog.error);
            eprintln!(
                "complete {query:?} {elapsed:?} files={} hits={}",
                dialog.results.files.len(),
                dialog.results.hits.len()
            );
        });
        // Results already own the immutable pre-edit snapshots. Keeping a
        // second String per source would inflate both replace and undo RSS.
        let verify = |cx: &VisualTestContext, changed: bool| {
            dialog.read_with(cx, |dialog, cx| {
                for file in &dialog.results.files {
                    let original = file.snapshot.text();
                    let expected = if changed {
                        original.replace(query, replacement)
                    } else {
                        original
                    };
                    assert!(file.buffer.read(cx).text() == expected);
                }
            });
        };
        if replace_all {
            run(&dialog, Operation::All, &mut cx);
            assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
            let start = Instant::now();
            run(&dialog, Operation::All, &mut cx);
            cx.condition(&dialog, |dialog, _| dialog.applying.is_none())
                .await;
            eprintln!("replace {:?}", start.elapsed());
            dialog.read_with(&cx, |dialog, _| {
                assert!(dialog.error.is_none(), "{:?}", dialog.error)
            });
            verify(&cx, true);
            eprintln!("STAGE checked_edit");
            let editor = workspace
                .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                .expect("undoable editor");
            let start = Instant::now();
            editor.update_in(&mut cx, |editor, window, cx| {
                editor.undo(&editor::actions::Undo, window, cx)
            });
            settle(&mut cx);
            eprintln!("undo {:?}", start.elapsed());
            verify(&cx, false);
            eprintln!("STAGE checked_undo");
        } else {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.hide_modal(window, cx)
            });
        }
        let expected = paths
            .iter()
            .filter(|path| path.extension() == Some("rs"))
            .filter_map(|path| {
                let source =
                    std::fs::read_to_string(root.join(path.as_unix_str())).expect("read source");
                let count = source.matches(query).count();
                (count > 0).then_some((path, count))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        dialog.read_with(&cx, |dialog, _| {
            assert!(!expected.is_empty());
            assert_eq!(dialog.results.files.len(), expected.len());
            assert_eq!(dialog.results.hits.len(), expected.values().sum::<usize>());
            for file in &dialog.results.files {
                let source = file.snapshot.text();
                assert_eq!(
                    expected.get(&file.key.path),
                    Some(&source.matches(query).count())
                );
                assert!(
                    std::fs::read_to_string(root.join(file.key.path.as_unix_str()))
                        .expect("read source")
                        == source
                );
            }
        });
    }
}

#[gpui::test]
async fn search_reuses_unchanged_entries_and_refreshes_changed_files(cx: &mut TestAppContext) {
    let (mut cx, _, dialog) = setup(cx, json!({"one.txt": "word", "two.txt": "word"}), "").await;
    let (tree, fs) = dialog.read_with(&cx, |dialog, cx| {
        let project = dialog.project.read(cx);
        (
            project.visible_worktrees(cx).next().expect("fixture"),
            project.fs().as_fake(),
        )
    });
    let original = tree.read_with(&cx, |tree, _| tree.snapshot());
    fs.pause_events();
    fs.insert_file(path!("/sample/two.txt"), b"word word".to_vec())
        .await;
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("word", window, cx));
    });
    settle(&mut cx);
    assert_eq!(contents(&buffers(&dialog, &cx), &cx), ["word", "word word"]);
    let current = tree.read_with(&cx, |tree, _| tree.snapshot());
    fs.unpause_events_and_flush();
    let changed = RelPath::from_unix_str("two.txt").expect("path");
    assert_eq!(current.entry_for_path(changed).expect("updated").size, 9);
    let unchanged = RelPath::from_unix_str("one.txt").expect("path");
    assert!(Arc::ptr_eq(
        &original.entry_for_path(unchanged).expect("original").path,
        &current.entry_for_path(unchanged).expect("unchanged").path,
    ));
}

#[gpui::test]
async fn cancelling_confirmed_replace_discards_pending_work(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(cx, json!({"a.txt":"one","b.txt":"one"}), "one").await;
    replace(&dialog, "two", &mut cx);
    let files = buffers(&dialog, &cx);
    run(&dialog, Operation::All, &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.confirm_all(window, cx);
        assert!(dialog.applying.is_some());
        dialog.cancel_confirmation(cx);
    });
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), ["one", "one"]);
}

fn assert_search_problem(dialog: &Entity<FindDialog>, cx: &mut VisualTestContext) {
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let expected = dialog.read(cx).error.as_deref();
        let tree: serde_json::Value = serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("search accessibility tree"),
        )
        .expect("accessibility JSON");
        let alerts = tree["nodes"]
            .as_object()
            .expect("search nodes")
            .values()
            .map(|node| &node["aria"])
            .filter(|aria| aria["role"] == "Alert")
            .map(|aria| aria["label"].as_str().expect("named search problem"))
            .collect::<Vec<_>>();
        assert_eq!(alerts, expected.into_iter().collect::<Vec<_>>());
    });
    // GPUI only retains selector bounds in debug builds.
    #[cfg(debug_assertions)]
    assert_eq!(
        cx.debug_bounds("find-empty-problem").is_some(),
        dialog.read_with(cx, |dialog, _| dialog.error.is_some())
    );
}

#[gpui::test]
async fn file_scopes_masks_cancellation_and_invalid_patterns(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(
        cx,
        json!({
            "src":{"lib.rs":"word word", "lib.js":"word", "a_test.rs":"word"},
            "src2":{"lib.rs":"word"}, "notes.txt":"word"
        }),
        "word",
    )
    .await;
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert_eq!(dialog.results.files.len(), 5);
        assert_eq!(dialog.results.hits.len(), 6);
        assert_eq!(dialog.results.rows.len(), 5);
        dialog.scope = Scope::Directory;
        dialog.use_mask = true;
        dialog
            .directory
            .update(cx, |editor, cx| editor.set_text("src", window, cx));
        dialog.mask.update(cx, |editor, cx| {
            editor.set_text("*.{rs,ts}, !*_test.rs", window, cx)
        });
    });
    settle(&mut cx);
    assert_eq!(contents(&buffers(&dialog, &cx), &cx), ["word word"]);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .mask
            .update(cx, |editor, cx| editor.set_text("[", window, cx));
    });
    settle(&mut cx);
    assert_search_problem(&dialog, &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert!(dialog.phase == Phase::Invalid);
        assert!(dialog.results.files.is_empty());
        dialog.use_mask = false;
        dialog.scope = Scope::Project;
        dialog.options.insert(SearchOptions::REGEX);
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("(", window, cx));
    });
    settle(&mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert!(dialog.phase == Phase::Invalid);
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("word", window, cx));
    });
    cx.run_until_parked();
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("notfound", window, cx));
    });
    settle(&mut cx);
    assert_search_problem(&dialog, &mut cx);
    dialog.read_with(&cx, |dialog, _| {
        assert!(dialog.phase == Phase::Ready);
        assert!(dialog.results.hits.is_empty());
        assert!(dialog.error.is_none());
    });
}

#[gpui::test]
async fn excluded_occurrences_captures_and_multifile_undo(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = setup(
        cx,
        json!({"a.txt":"甲 item1 item2", "b.txt":"item3"}),
        "item([0-9])",
    )
    .await;
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.options.insert(SearchOptions::REGEX);
        dialog.schedule(window, cx);
    });
    replace(&dialog, "part$1", &mut cx);
    let files = buffers(&dialog, &cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert_eq!(dialog.results.rows.len(), 3);
        assert_eq!(
            dialog
                .replacement_preview
                .as_ref()
                .map(|(_, new)| new.as_ref()),
            Some("part1")
        );
        dialog.toggle_excluded(1, window, cx);
    });
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(contents(&files, &cx), ["甲 item1 item2", "item3"]);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(contents(&files, &cx), ["甲 part1 item2", "part3"]);
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("undoable editor");
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.undo(&editor::actions::Undo, window, cx)
    });
    assert_eq!(contents(&files, &cx), ["甲 item1 item2", "item3"]);
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.redo(&editor::actions::Redo, window, cx)
    });
    assert_eq!(contents(&files, &cx), ["甲 part1 item2", "part3"]);
}

#[gpui::test]
async fn stale_second_file_prevents_all_edits(cx: &mut TestAppContext) {
    second_file_prevents_all_edits(cx, false).await;
}

#[gpui::test]
async fn readonly_second_file_prevents_all_edits(cx: &mut TestAppContext) {
    second_file_prevents_all_edits(cx, true).await;
}

async fn second_file_prevents_all_edits(cx: &mut TestAppContext, readonly: bool) {
    let (mut cx, _workspace, dialog) = setup(cx, json!({"a.txt":"one","b.txt":"one"}), "one").await;
    replace(&dialog, "two", &mut cx);
    let files = buffers(&dialog, &cx);
    run(&dialog, Operation::All, &mut cx);
    files
        .last()
        .expect("second file")
        .update(&mut cx, |buffer, cx| {
            if readonly {
                buffer.set_capability(language::Capability::ReadOnly, cx)
            } else {
                buffer.set_text("manual", cx);
            }
        });
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(
        contents(&files, &cx),
        ["one", if readonly { "one" } else { "manual" }]
    );
    assert!(dialog.read_with(&cx, |dialog, _| dialog.error.is_some()));
}

#[gpui::test]
async fn replace_selected_preserves_exclusions_and_case(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(cx, json!({"a.txt":"OLD Old old"}), "old").await;
    dialog.update(&mut cx, |dialog, _| dialog.preserve_case = true);
    replace(&dialog, "longer", &mut cx);
    let files = buffers(&dialog, &cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.toggle_excluded(1, window, cx)
    });
    run(&dialog, Operation::Selected, &mut cx);
    assert_eq!(contents(&files, &cx), ["LONGER Old old"]);
    dialog.read_with(&cx, |dialog, _| {
        assert_eq!(dialog.results.excluded, 1);
        assert_eq!(dialog.results.selected, 1);
    });
    replace(&dialog, "", &mut cx);
    run(&dialog, Operation::Selected, &mut cx);
    assert_eq!(contents(&files, &cx), ["LONGER Old "]);
}

#[gpui::test]
async fn truncated_results_are_bounded_and_cannot_replace(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) =
        setup(cx, json!({"large.txt": "hit ".repeat(12_000)}), "hit").await;
    replace(&dialog, "oops", &mut cx);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Limited);
        assert_eq!(dialog.results.hits.len(), Search::MAX_SEARCH_RESULT_RANGES);
        assert!(!dialog.can_run(Operation::All, cx));
        assert!(!dialog.can_run(Operation::Selected, cx));
    });
}

#[gpui::test]
async fn retained_results_and_jump_use_real_buffers(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = setup(
        cx,
        json!({"a.txt":"first word\nsecond word", "b.txt":"word"}),
        "word",
    )
    .await;
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.navigate(false, window, cx);
        dialog.jump(false, window, cx);
    });
    settle(&mut cx);
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("opened result");
    editor.update(&mut cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        let selection = editor
            .selections
            .newest::<editor::MultiBufferOffset>(&snapshot);
        assert_eq!(selection.start.0..selection.end.0, 18..22);
    });
    cx.dispatch_action(FindInFiles);
    settle(&mut cx);
    let dialog = workspace
        .read_with(&cx, |workspace, cx| {
            workspace.active_modal::<FindDialog>(cx)
        })
        .expect("reopened");
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert_eq!(dialog.query.read(cx).text(cx), "word");
        dialog.scope = Scope::Open;
        dialog.schedule(window, cx);
    });
    settle(&mut cx);
    assert_eq!(buffers(&dialog, &cx).len(), 1);
    run(&dialog, Operation::Open, &mut cx);
    workspace.read_with(&cx, |workspace, cx| {
        let result = workspace
            .active_item_as::<Editor>(cx)
            .expect("retained results");
        assert!(result.read(cx).read_only(cx));
        assert!(result.read(cx).text(cx).contains("second word"));
    });
}

#[gpui::test]
async fn syntax_context_preserves_offsets_and_constrains_replacement(cx: &mut TestAppContext) {
    let source = "fn marker() {\n    // marker\n    let s = \"marker\";\n}\n";
    let (mut cx, _workspace, dialog) = setup(cx, json!({"sample.rs":source}), "marker").await;
    for (context, expected) in [
        (SearchContext::Code, vec![0]),
        (SearchContext::Comments, vec![1]),
        (SearchContext::ExceptComments, vec![0, 2]),
        (SearchContext::ExceptStrings, vec![0, 1]),
        (SearchContext::Strings, vec![2]),
    ] {
        dialog.update_in(&mut cx, |dialog, window, cx| {
            dialog.context = context;
            dialog.schedule(window, cx);
        });
        settle(&mut cx);
        dialog.read_with(&cx, |dialog, _| {
            let rows = dialog
                .results
                .hits
                .iter()
                .map(|hit| hit.point.row)
                .collect::<Vec<_>>();
            assert_eq!(rows, expected, "{context:?}");
        });
    }
    let files = buffers(&dialog, &cx);
    replace(&dialog, "changed", &mut cx);
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(
        contents(&files, &cx),
        [source.replace("\"marker\"", "\"changed\"")]
    );
}

#[gpui::test]
async fn changing_replacement_revokes_confirmation_and_escape_cancels(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(cx, json!({"file.txt":"a a a"}), "a").await;
    let files = buffers(&dialog, &cx);
    replace(&dialog, "b", &mut cx);
    run(&dialog, Operation::All, &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .replacement
            .update(cx, |editor, cx| editor.set_text("c", window, cx));
    });
    settle(&mut cx);
    assert!(!dialog.read_with(&cx, |dialog, _| dialog.confirming));
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    cx.dispatch_action(ReplaceAll);
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    assert_eq!(contents(&files, &cx), ["a a a"]);
    cx.dispatch_action(menu::Cancel);
    settle(&mut cx);
    assert!(!dialog.read_with(&cx, |dialog, _| dialog.confirming));
    assert_eq!(contents(&files, &cx), ["a a a"]);
}

#[gpui::test]
async fn directory_limits_candidates_before_the_match_budget(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = setup(
        cx,
        json!({
            "a.txt":"hit ".repeat(12_000), "src":{"test.rs":"hit\nhit", "test.ts":"hit"},
            "src2":{"test.rs":"hit"}, "test.rs":"hit"
        }),
        "",
    )
    .await;
    let root = dialog.read_with(&cx, |dialog, _| dialog.root.expect("root"));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.hide_modal(window, cx);
    });
    let preset = OpenFindInFiles {
        query: "hit".to_owned(),
        mask: Some("test.r?".into()),
        directory: Some(FindInDirectory {
            replace: true,
            worktree_id: root,
            directory: "src".to_owned(),
        }),
        scope: Scope::Directory,
        replacement: Some("new".into()),
        whole_word: true,
        case_sensitive: true,
        ..Default::default()
    };
    cx.dispatch_action(preset.clone());
    settle(&mut cx);
    let dialog = workspace
        .read_with(&cx, |workspace, cx| {
            workspace.active_modal::<FindDialog>(cx)
        })
        .expect("directory dialog");
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Ready);
        assert_eq!(dialog.preset(cx), preset);
        assert_eq!(dialog.results.hits.len(), 2);
        assert_eq!(dialog.results.files.len(), 1);
        assert_eq!(
            dialog
                .results
                .files
                .first()
                .expect("folder match")
                .key
                .path
                .as_unix_str(),
            "src/test.rs"
        );
    });
}

#[gpui::test]
async fn large_batched_search_replaces_only_remaining_hits(cx: &mut TestAppContext) {
    let mut files = serde_json::Map::new();
    for index in 0..128 {
        files.insert(
            format!("sample-{index:03}.txt"),
            json!("one one\n".repeat(32)),
        );
    }
    let (mut cx, _workspace, dialog) = setup(cx, serde_json::Value::Object(files), "one").await;
    let files = buffers(&dialog, &cx);
    assert_eq!(files.len(), 128);
    replace(&dialog, "two", &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert_eq!(dialog.results.hits.len(), 8192);
        for index in (0..8192).step_by(2) {
            dialog.toggle_excluded(index, window, cx);
        }
    });
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(
        contents(&files, &cx)
            .iter()
            .all(|text| text == &"one two\n".repeat(32))
    );
}

#[test]
fn invalid_masks_never_broaden_the_search() {
    for mask in [
        "/src/*.rs",
        "../src/*.rs",
        "!/src/*.rs",
        "*.rs, !../foo",
        "C:\\src\\*.rs",
        "!",
        "src/../../*.rs",
    ] {
        assert!(file_masks(mask).is_err(), "invalid mask accepted: {mask}");
    }
}

#[gpui::test]
async fn syntax_filters_exclude_spanning_matches_and_unknown_languages(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(
        cx,
        json!({
            "src.rs":"fn f() { let x = \"old\"; }",
            "info.txt":"let x = 3;"
        }),
        "let x = .*;",
    )
    .await;
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.options.insert(SearchOptions::REGEX);
        dialog.context = SearchContext::ExceptStrings;
        dialog.schedule(window, cx);
    });
    settle(&mut cx);
    assert!(buffers(&dialog, &cx).is_empty());
}

#[gpui::test]
async fn ignored_ancestor_hides_untracked_open_buffer(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = setup(
        cx,
        json!({
            ".git":{}, ".gitignore":"generated/\n", "generated":{"existing.rs":"old"}
        }),
        "",
    )
    .await;
    let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
    let file = project
        .update(&mut cx, |project, cx| {
            project.open_local_buffer(path!("/sample/generated/new.rs"), cx)
        })
        .await
        .expect("new file under ignored root");
    file.update(&mut cx, |buffer, cx| {
        buffer.set_text("needle", cx);
    });
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("needle", window, cx));
    });
    settle(&mut cx);
    assert!(buffers(&dialog, &cx).is_empty());
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.options.insert(SearchOptions::INCLUDE_IGNORED);
        dialog.schedule(window, cx);
    });
    settle(&mut cx);
    assert_eq!(buffers(&dialog, &cx), [file]);
}

#[gpui::test]
fn desktop_search_shortcuts_resolve_in_editor_and_modal_contexts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        let mut editor = gpui::KeyContext::parse("Editor").expect("editor context");
        editor.set("mode", "full");
        let workspace = gpui::KeyContext::parse("Workspace").expect("workspace context");
        let pane = gpui::KeyContext::parse("Pane").expect("pane context");
        let popup = gpui::KeyContext::parse("FindInFiles").expect("popup context");
        let input = gpui::KeyContext::parse("Editor").expect("field context");
        for (platform, modifier) in [("macos", "cmd"), ("windows", "ctrl"), ("linux", "ctrl")] {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                &format!("keymaps/default-{platform}.json"),
                cx,
            )
            .expect("default keymap");
            let keymap = gpui::Keymap::new(bindings);
            let resolve = |key: &str, contexts: &[gpui::KeyContext]| {
                let key = gpui::Keystroke::parse_with_os(key, cx.platform_info().os).expect("key");
                keymap
                    .bindings_for_input(&[key], contexts)
                    .0
                    .first()
                    .map(|binding| binding.action().name().to_owned())
            };
            let contexts = [workspace.clone(), pane.clone(), editor.clone()];
            for (key, action) in [
                ("f", "buffer_search::Deploy"),
                ("r", "buffer_search::DeployReplace"),
                ("shift-f", "search::FindInFiles"),
                ("shift-r", "search::ReplaceInFiles"),
            ] {
                assert_eq!(
                    resolve(&format!("{modifier}-{key}"), &contexts).as_deref(),
                    Some(action),
                    "{platform} {key}"
                );
            }
            let contexts = [workspace.clone(), popup.clone(), input.clone()];
            for (key, action) in [
                ("escape", "menu::Cancel"),
                ("down", "menu::SelectNext"),
                ("enter", "menu::Confirm"),
                ("alt-shift-enter", "search::ReplaceAll"),
            ] {
                assert_eq!(
                    resolve(key, &contexts).as_deref(),
                    Some(action),
                    "{platform} {key}"
                );
            }
        }
    });
}

#[gpui::test]
async fn editor_unfolds_only_changed_buffers_after_replacement(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = setup(
        cx,
        json!({"one.rs":"fn one() {}", "two.rs":"fn two() {}"}),
        "fn",
    )
    .await;
    replace(&dialog, "pub fn", &mut cx);
    let files = buffers(&dialog, &cx);
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("results");
    let first = files.first().expect("first file");
    let first_id = first.read_with(&cx, |buffer, _| buffer.remote_id());
    let second_id = files
        .last()
        .expect("last file")
        .read_with(&cx, |buffer, _| buffer.remote_id());
    editor.update(&mut cx, |editor, cx| {
        assert!(editor.display_text(cx).contains("pub fn one"));
        editor.fold_buffer(first_id, cx);
        editor.fold_buffer(second_id, cx);
    });
    cx.run_until_parked();
    editor.update_in(&mut cx, |editor, window, cx| {
        let start = editor
            .buffer()
            .read(cx)
            .snapshot(cx)
            .anchor_in_buffer(first.read(cx).anchor_before(0))
            .expect("first excerpt");
        editor.transact(window, cx, |editor, _, cx| {
            editor.edit([(start..start, "unsafe ")], cx)
        });
    });
    cx.run_until_parked();
    editor.update(&mut cx, |editor, cx| {
        assert!(!editor.is_buffer_folded(first_id, cx));
        assert!(editor.is_buffer_folded(second_id, cx));
        assert!(editor.display_text(cx).contains("unsafe pub fn one"));
    });
}

const STRUCTURAL_COMMIT: &str = "0123456789012345678901234567890123456789";

async fn switch_structural_branch(fs: &FakeFs, branch: &str) {
    fs.insert_file(
        path!("/sample/.git/HEAD"),
        format!("ref: refs/heads/{branch}\n").into_bytes(),
    )
    .await;
    fs.set_branch_name(path!("/sample/.git").as_ref(), Some(branch));
}

async fn structural_dialog(
    cx: &mut TestAppContext,
) -> (VisualTestContext, Entity<Workspace>, Entity<FindDialog>) {
    init(cx);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/sample"),
        json!({
            ".git": {"refs": {"heads": {
                "main": format!("{STRUCTURAL_COMMIT}\n"),
                "experiment": format!("{STRUCTURAL_COMMIT}\n"),
            }}},
            "a.rs": "fn a() { send(  order ); /* send(order) */ }",
            "b.rs": "fn b() { send(other); let text = \"send(other)\"; }",
            "c.txt": "send(opaque)",
        }),
    )
    .await;
    fs.with_git_state(path!("/sample/.git").as_ref(), false, |state| {
        for reference in ["HEAD", "refs/heads/main", "refs/heads/experiment"] {
            state
                .refs
                .insert(reference.to_owned(), STRUCTURAL_COMMIT.to_owned());
        }
    })
    .expect("shared commit");
    switch_structural_branch(&fs, "main").await;
    let project = Project::test_with_worktree_trust(fs, [path!("/sample").as_ref()], cx).await;
    cx.update(|cx| {
        let project = project.read(cx);
        project.languages().add(language::rust_lang());
        let store = project.worktree_store();
        let roots = project
            .visible_worktrees(cx)
            .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
            .collect();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| trust.trust(&store, roots, cx));
    });
    let current = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/sample/a.rs"), cx)
        })
        .await
        .expect("source");
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_project_item::<Editor>(
            None,
            current.clone(),
            true,
            true,
            true,
            false,
            window,
            cx,
        )
    });
    settle(&mut cx);
    cx.dispatch_action(StructuralReplace);
    let dialog = workspace
        .read_with(&cx, |workspace, cx| {
            workspace.active_modal::<FindDialog>(cx)
        })
        .expect("structural replace action");
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert!(dialog.context == SearchContext::Structural && dialog.replace);
        assert_eq!(dialog.current.as_ref(), Some(&current));
        dialog.query.update(cx, |editor, cx| {
            editor.set_text("send($item:identifier$)", window, cx)
        });
        dialog.replacement.update(cx, |editor, cx| {
            editor.set_text("publish($item$)", window, cx)
        });
    });
    settle(&mut cx);
    dialog.read_with(&cx, |dialog, _| {
        assert!(dialog.phase == Phase::Ready, "{:?}", dialog.error);
        assert_eq!(dialog.results.files.len(), 2);
        assert_eq!(dialog.results.hits.len(), 2);
    });
    (cx, workspace, dialog)
}

#[gpui::test]
async fn structural_replace_rejects_a_checkout_before_the_repository_scan(cx: &mut TestAppContext) {
    assert_pending_checkout_rejected(false, cx).await;
}

#[gpui::test]
async fn structural_replace_rejects_a_round_trip_before_the_repository_scan(
    cx: &mut TestAppContext,
) {
    assert_pending_checkout_rejected(true, cx).await;
}

async fn assert_pending_checkout_rejected(return_to_main: bool, cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(&cx, |project, _| project.fs().as_fake());
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    fs.pause_events();
    switch_structural_branch(&fs, "experiment").await;
    if return_to_main {
        switch_structural_branch(&fs, "main").await;
    }
    cx.dispatch_action(menu::Confirm);
    settle(&mut cx);
    project.read_with(&cx, |project, cx| {
        let repository = project
            .repositories(cx)
            .values()
            .next()
            .expect("repository");
        assert_eq!(
            repository
                .read(cx)
                .branch
                .as_ref()
                .expect("cached branch")
                .name(),
            "main"
        );
    });
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Invalid);
        assert_eq!(
            dialog.error.as_deref(),
            Some(ui::t(
                "The Git branch or commit changed. Request another preview."
            ))
        );
        assert!(!dialog.can_run(Operation::All, cx));
    });
    for file in &files {
        assert!(file.update(&mut cx, |buffer, cx| buffer.undo(cx)).is_none());
    }
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn structural_replace_rejects_a_branch_round_trip_during_confirmation(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, dialog) = structural_dialog(cx).await;
    let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(&cx, |project, _| project.fs().as_fake());
    let assert_branch = |branch: &str, cx: &VisualTestContext| {
        project.read_with(cx, |project, cx| {
            let repository = project
                .repositories(cx)
                .values()
                .next()
                .expect("repository");
            let repository = repository.read(cx);
            assert_eq!(repository.branch.as_ref().expect("branch").name(), branch);
            assert_eq!(
                repository.head_commit.as_ref().expect("HEAD").sha.as_ref(),
                STRUCTURAL_COMMIT
            );
        });
    };
    assert_branch("main", &cx);
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    assert_eq!(original.len(), 2);
    cx.dispatch_action(ReplaceAll);
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    switch_structural_branch(&fs, "experiment").await;
    settle(&mut cx);
    assert_branch("experiment", &cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert!(!dialog.confirming);
        assert!(dialog.query.focus_handle(cx).is_focused(window));
        assert_eq!(dialog.results.hits.len(), 2);
        assert!(!dialog.can_run(Operation::Selected, cx));
    });
    switch_structural_branch(&fs, "main").await;
    settle(&mut cx);
    assert_branch("main", &cx);
    cx.dispatch_action(menu::Confirm);
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(!dialog.confirming);
        assert!(dialog.error.is_some());
        assert!(!dialog.can_run(Operation::All, cx));
    });
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, cx| dialog.can_run(Operation::All, cx)));
}

#[gpui::test]
async fn structural_replace_never_adopts_new_versions_while_searching(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    let last = files.last().expect("last file");
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.schedule(window, cx);
        last.update(cx, |buffer, cx| {
            buffer.set_text("fn b() { send(another); }", cx);
            assert!(buffer.undo(cx).is_some());
        });
    });
    settle(&mut cx);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Invalid, "{:?}", dialog.error);
        assert!(!dialog.can_run(Operation::All, cx));
    });
    assert_eq!(contents(&files, &cx), original);
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, cx| dialog.can_run(Operation::All, cx)));
}

#[gpui::test]
async fn structural_search_shows_access_changes_instead_of_a_pattern_error(
    cx: &mut TestAppContext,
) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    dialog.update_in(&mut cx, |dialog, _, cx| {
        let store = dialog.project.read(cx).worktree_store();
        let root = dialog
            .project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(root)].into_iter().collect(),
                    cx,
                );
            });
    });
    settle(&mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Invalid && dialog.results.hits.is_empty());
        assert_eq!(
            dialog.error.as_deref(),
            Some(ui::t(
                "Open a trusted source file with a syntax grammar to search its language."
            ))
        );
        assert!(!dialog.can_run(Operation::All, cx));
    });
    assert_search_problem(&dialog, &mut cx);
}

#[gpui::test]
async fn structural_replace_rejects_lost_trust_even_if_restored_before_confirmation(
    cx: &mut TestAppContext,
) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert!(dialog.confirming);
        let project = dialog.project.read(cx);
        let store = project.worktree_store();
        let root = project
            .visible_worktrees(cx)
            .next()
            .expect("tree")
            .read(cx)
            .id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(root)].into_iter().collect(),
                    cx,
                );
                trust.trust(
                    &store,
                    [PathTrust::Worktree(root)].into_iter().collect(),
                    cx,
                );
            });
        // These events are delivered after this update. The action must fail independently.
        dialog.confirm_all(window, cx);
        assert!(dialog.applying.is_none());
    });
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(!dialog.confirming);
        assert!(dialog.error.is_some());
        assert!(!dialog.can_run(Operation::All, cx));
    });
}

#[gpui::test]
async fn structural_replace_rejects_same_path_recreated_during_confirmation(
    cx: &mut TestAppContext,
) {
    use fs::Fs as _;
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    let fs = dialog.read_with(&cx, |dialog, cx| dialog.project.read(cx).fs().as_fake());
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    // Disk operations can complete before the worktree watcher runs.
    fs.pause_events();
    fs.rename(
        path!("/sample/b.rs").as_ref(),
        path!("/sample/moved.rs").as_ref(),
        Default::default(),
    )
    .await
    .expect("rename last file");
    fs.insert_file(
        path!("/sample/b.rs"),
        original.last().expect("b.rs").as_bytes().to_vec(),
    )
    .await;
    settle(&mut cx);
    cx.dispatch_action(menu::Confirm);
    settle(&mut cx);
    fs.unpause_events_and_flush();
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(!dialog.confirming);
        assert!(dialog.error.is_some());
        assert!(!dialog.can_run(Operation::All, cx));
    });
    assert!(
        files
            .first()
            .expect("first target")
            .update(&mut cx, |buffer, cx| buffer.undo(cx))
            .is_none()
    );
}

#[gpui::test]
async fn structural_replace_rejects_closing_the_last_target_editor(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    let last = files.last().expect("last target");
    let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_project_item::<Editor>(
            None,
            last.clone(),
            false,
            false,
            true,
            false,
            window,
            cx,
        )
    });
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());
    pane.update_in(&mut cx, |pane, window, cx| {
        pane.remove_item(editor.entity_id(), false, false, window, cx);
    });
    settle(&mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.confirm_all(window, cx));
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Invalid);
        assert!(dialog.error.is_some());
        assert!(!dialog.can_run(Operation::All, cx));
    });
}

#[gpui::test]
async fn structural_replace_rejects_an_edit_and_undo_after_confirm(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.confirm_all(window, cx);
        assert!(dialog.applying.is_some());
        files.last().expect("last target").update(cx, |buffer, cx| {
            buffer.set_text("fn b() { send(changed); }", cx);
            assert!(buffer.undo(cx).is_some());
        });
    });
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.applying.is_none());
        assert!(dialog.error.is_some());
        assert!(!dialog.can_run(Operation::All, cx));
    });
    assert!(
        files
            .first()
            .expect("first target")
            .update(&mut cx, |buffer, cx| buffer.undo(cx))
            .is_none()
    );
}

#[gpui::test]
async fn structural_replace_excluding_a_file_requires_fresh_confirmation(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    cx.dispatch_action(menu::SelectNext);
    cx.dispatch_action(ReplaceAll);
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    cx.dispatch_action(ToggleExcluded);
    settle(&mut cx);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(!dialog.confirming);
        assert_eq!(dialog.results.excluded, 1);
        assert!(!dialog.can_run(Operation::Selected, cx));
    });
    assert_eq!(contents(&files, &cx), original);
    cx.dispatch_action(ReplaceAll);
    settle(&mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    cx.dispatch_action(menu::Confirm);
    settle(&mut cx);
    let changed = contents(&files, &cx);
    assert!(changed.first().expect("a.rs").contains("publish(order)"));
    assert_eq!(changed.last(), original.last());
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("transaction");
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.undo(&editor::actions::Undo, window, cx)
    });
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
}

#[gpui::test]
async fn structural_replace_selected_keeps_the_excluded_target(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    // A result-only file has no editor keeping its buffer alive during refresh.
    let original = contents(&buffers(&dialog, &cx), &cx);
    let current = dialog.read_with(&cx, |dialog, _| dialog.current.clone().expect("source"));
    cx.dispatch_action(menu::SelectNext);
    cx.dispatch_action(ToggleExcluded);
    cx.dispatch_action(menu::SelectPrevious);
    cx.dispatch_action(ReplaceNext);
    settle(&mut cx);
    assert!(current.read_with(&cx, |buffer, _| buffer.text().contains("publish(order)")));
    assert_eq!(
        contents(&buffers(&dialog, &cx), &cx).last(),
        original.last()
    );
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Ready, "{:?}", dialog.error);
        assert_eq!(dialog.results.hits.len(), 1);
        assert_eq!(dialog.results.excluded, 1);
        assert!(!dialog.can_run(Operation::Selected, cx));
        assert!(!dialog.can_run(Operation::All, cx));
    });
}

#[gpui::test]
async fn structural_replace_verifies_two_files_and_undo_restores_both(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let first = files.first().expect("open source");
    first.update(&mut cx, |buffer, cx| {
        buffer.set_text(format!("{} // unsaved", buffer.text()), cx);
    });
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    assert_eq!(buffers(&dialog, &cx), files);
    let original = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    assert_eq!(contents(&files, &cx), original);
    run(&dialog, Operation::All, &mut cx);
    let changed = contents(&files, &cx);
    assert!(
        changed
            .iter()
            .any(|source| source.contains("publish(order); /* send(order) */"))
    );
    assert!(
        changed
            .iter()
            .any(|source| source.contains("publish(other); let text = \"send(other)\";"))
    );
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("transaction");
    editor.update_in(&mut cx, |editor, window, cx| {
        assert!(editor.buffer().read(cx).as_singleton().is_none());
        editor.undo(&editor::actions::Undo, window, cx)
    });
    settle(&mut cx);
    assert_eq!(contents(&files, &cx), original);
    assert!(first.read_with(&cx, |buffer, _| buffer.is_dirty()));
    assert!(
        !files
            .last()
            .expect("other source")
            .read_with(&cx, |buffer, _| buffer.is_dirty())
    );
}

#[gpui::test]
async fn structural_replace_rejects_a_changed_last_file_and_malformed_output(
    cx: &mut TestAppContext,
) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    for replacement in ["publish($missing$)", "publish(("] {
        replace(&dialog, replacement, &mut cx);
        run(&dialog, Operation::All, &mut cx);
        run(&dialog, Operation::All, &mut cx);
        assert!(dialog.read_with(&cx, |dialog, _| dialog.error.is_some()));
        assert_eq!(contents(&files, &cx), original);
    }
    replace(&dialog, "publish($item$)", &mut cx);
    run(&dialog, Operation::All, &mut cx);
    files
        .last()
        .expect("second file")
        .update(&mut cx, |buffer, cx| {
            buffer.set_text("fn unrelated() {}", cx)
        });
    let altered = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.error.is_some()));
    assert_eq!(contents(&files, &cx), altered);
}

#[gpui::test]
async fn text_replace_rechecks_all_file_policies_on_confirm(cx: &mut TestAppContext) {
    let (mut cx, _workspace, dialog) = setup(
        cx,
        json!({
            "a.rs": "fn before() {}", "b.rs": "fn before() {}"
        }),
        "before",
    )
    .await;
    replace(&dialog, "after", &mut cx);
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    cx.update(|_, cx| {
        gpui::BorrowAppContext::update_global::<SettingsStore, _>(cx, |store, cx| {
            store
                .set_user_settings(r#"{"read_only_files":["**/b.rs"]}"#, cx)
                .result()
                .expect("read-only policy");
        })
    });
    settle(&mut cx);
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(contents(&files, &cx), original);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.error.is_some()));
}

#[gpui::test]
async fn structural_replace_rechecks_read_only_settings_after_confirmation(
    cx: &mut TestAppContext,
) {
    let (mut cx, _workspace, dialog) = structural_dialog(cx).await;
    let files = buffers(&dialog, &cx);
    let original = contents(&files, &cx);
    run(&dialog, Operation::All, &mut cx);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.confirming));
    cx.update(|_, cx| {
        gpui::BorrowAppContext::update_global::<SettingsStore, _>(cx, |store, cx| {
            store
                .set_user_settings(r#"{"read_only_files":["**/b.rs"]}"#, cx)
                .result()
                .expect("read-only policy");
        })
    });
    settle(&mut cx);
    assert!(!dialog.read_with(&cx, |dialog, _| dialog.confirming));
    dialog.update_in(&mut cx, |dialog, window, cx| dialog.schedule(window, cx));
    settle(&mut cx);
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    assert_eq!(contents(&files, &cx), original);
    assert!(dialog.read_with(&cx, |dialog, _| dialog.error.is_some()));
}

#[gpui::test]
async fn replace_all_undo_in_each_file_preserves_unsaved_edits(cx: &mut TestAppContext) {
    let on_disk = "fn original() {}";
    let unsaved = "fn target() { /* 未保存 */ target(); }";
    let second = "fn second() { target(); }";
    let (mut cx, workspace, dialog) = setup(cx, json!({"a.rs": on_disk, "b.rs": second}), "").await;
    let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
    let first = project
        .update(&mut cx, |project, cx| {
            project.open_local_buffer(path!("/sample/a.rs"), cx)
        })
        .await
        .expect("first buffer");
    first.update(&mut cx, |buffer, cx| {
        buffer.set_text(unsaved, cx);
    });
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("target", window, cx));
    });
    settle(&mut cx);
    let files = buffers(&dialog, &cx);
    assert_eq!(files.first(), Some(&first));
    assert_eq!(contents(&files, &cx), [unsaved, second]);
    replace(&dialog, "renamed_target", &mut cx);
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    let renamed_second = second.replace("target", "renamed_target");
    assert_eq!(
        contents(&files, &cx),
        [
            unsaved.replace("target", "renamed_target"),
            renamed_second.clone()
        ]
    );

    let undo_file = |file: &Entity<Buffer>, cx: &mut VisualTestContext| {
        let editor = workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_project_item::<Editor>(
                None,
                file.clone(),
                true,
                true,
                true,
                false,
                window,
                cx,
            )
        });
        editor.update_in(cx, |editor, window, cx| {
            assert_eq!(editor.buffer().read(cx).as_singleton().as_ref(), Some(file));
            editor.undo(&editor::actions::Undo, window, cx);
        });
        settle(cx);
    };
    undo_file(&first, &mut cx);
    assert_eq!(contents(&files, &cx), [unsaved, renamed_second.as_str()]);
    assert!(first.read_with(&cx, |buffer, _| buffer.is_dirty()));
    let other = files.last().expect("second file");
    undo_file(other, &mut cx);
    assert_eq!(contents(&files, &cx), [unsaved, second]);
    assert!(!other.read_with(&cx, |buffer, _| buffer.is_dirty()));
    undo_file(&first, &mut cx);
    assert_eq!(contents(&files, &cx), [on_disk, second]);
    assert!(!first.read_with(&cx, |buffer, _| buffer.is_dirty()));
}

const RUST_MATCH: &str = "fn marker() {\n    // 注释 marker\n}\n";

async fn rust_results_without_language_server(
    cx: &mut TestAppContext,
) -> (VisualTestContext, Entity<Workspace>, Entity<FindDialog>) {
    let mut sources = serde_json::Map::new();
    sources.insert(".git".into(), json!({}));
    // Ignored entries also bypass the editor's LSP registration path.
    sources.insert(".gitignore".into(), json!("sample-063.rs\n"));
    for index in 0..64 {
        sources.insert(format!("sample-{index:03}.rs"), json!(RUST_MATCH));
    }
    let (mut cx, workspace, dialog) = setup(cx, serde_json::Value::Object(sources), "").await;
    cx.update(|_, cx| {
        gpui::BorrowAppContext::update_global::<SettingsStore, _>(cx, |store, cx| {
            store
                .set_user_settings(r#"{"enable_language_server":false}"#, cx)
                .result()
                .expect("disable language servers");
        })
    });
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.options.insert(SearchOptions::INCLUDE_IGNORED);
        dialog
            .query
            .update(cx, |editor, cx| editor.set_text("marker", window, cx));
    });
    settle(&mut cx);
    dialog.read_with(&cx, |dialog, cx| {
        assert!(dialog.phase == Phase::Ready, "{:?}", dialog.error);
        assert_eq!(dialog.results.files.len(), 64);
        assert_eq!(dialog.results.hits.len(), 128);
        for file in dialog.results.files.iter().skip(1) {
            let buffer = file.buffer.read(cx);
            assert!(buffer.is_syntax_deferred(), "{}", file.path);
            assert_eq!(
                buffer.snapshot().syntax_layers().count(),
                0,
                "{}",
                file.path
            );
        }
    });
    (cx, workspace, dialog)
}

fn assert_rust_function(file: &Entity<Buffer>, name: &str, cx: &VisualTestContext) -> usize {
    file.read_with(cx, |buffer, _| {
        assert!(!buffer.is_syntax_deferred());
        let snapshot = buffer.snapshot();
        assert_eq!(snapshot.syntax_layers().count(), 1);
        let text = snapshot.text();
        let path = snapshot.file().expect("Rust file").path().as_unix_str();
        let declaration =
            language::declaration_at(&snapshot, &text, path.as_ref(), 3..3 + name.len())
                .expect("function in current syntax tree");
        assert_eq!(declaration.name, name);
        snapshot.syntax_update_count()
    })
}

#[gpui::test]
async fn comment_search_restores_deferred_rust_buffers_before_jump(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = rust_results_without_language_server(cx).await;
    let files = buffers(&dialog, &cx);
    let preview = files.first().expect("preview");
    let last = files.last().expect("offscreen file");
    let preview_count = assert_rust_function(preview, "marker", &cx);
    let last_count = last.read_with(&cx, |buffer, _| buffer.snapshot().syntax_update_count());
    dialog.update_in(&mut cx, |dialog, window, cx| {
        dialog.context = SearchContext::Comments;
        dialog.schedule(window, cx);
    });
    settle(&mut cx);
    assert_eq!(buffers(&dialog, &cx), files);
    let start = RUST_MATCH.rfind("marker").expect("comment match");
    let expected = start..start + "marker".len();
    dialog.update_in(&mut cx, |dialog, window, cx| {
        assert_eq!(dialog.results.hits.len(), files.len());
        assert!(dialog.results.hits.iter().all(|hit| hit.range == expected));
        dialog.navigate(true, window, cx);
        dialog.jump(false, window, cx);
    });
    settle(&mut cx);
    let opened = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("jump destination");
    opened.update(&mut cx, |editor, cx| {
        assert_eq!(editor.buffer().read(cx).as_singleton().as_ref(), Some(last));
        let snapshot = editor.display_snapshot(cx);
        let selection = editor
            .selections
            .newest::<editor::MultiBufferOffset>(&snapshot);
        assert_eq!(selection.start.0..selection.end.0, expected);
    });
    assert_eq!(assert_rust_function(preview, "marker", &cx), preview_count);
    assert_eq!(assert_rust_function(last, "marker", &cx), last_count + 1);
}

#[gpui::test]
async fn scrolling_after_replace_parses_visible_rust_without_lsp(cx: &mut TestAppContext) {
    let (mut cx, workspace, dialog) = rust_results_without_language_server(cx).await;
    let files = buffers(&dialog, &cx);
    let last = files.last().expect("offscreen file");
    let count = last.read_with(&cx, |buffer, _| buffer.snapshot().syntax_update_count());
    replace(&dialog, "updated_marker", &mut cx);
    run(&dialog, Operation::All, &mut cx);
    run(&dialog, Operation::All, &mut cx);
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("replacement results");
    assert_rust_function(files.get(1).expect("first screen"), "updated_marker", &cx);
    last.read_with(&cx, |buffer, _| {
        assert_eq!(
            buffer.text(),
            RUST_MATCH.replace("marker", "updated_marker")
        );
        assert!(buffer.is_syntax_deferred());
        assert_eq!(buffer.snapshot().syntax_layers().count(), 0);
        assert_eq!(buffer.snapshot().syntax_update_count(), count);
    });
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
    });
    settle(&mut cx);
    assert_eq!(assert_rust_function(last, "updated_marker", &cx), count + 1);
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.undo(&editor::actions::Undo, window, cx);
    });
    settle(&mut cx);
    assert!(contents(&files, &cx).iter().all(|text| text == RUST_MATCH));
    assert_rust_function(last, "marker", &cx);
}
