use super::{replace::Operation, *};
use gpui::{TestAppContext, VisualTestContext};
use project::FakeFs;
use serde_json::json;
use settings::SettingsStore;
use util::path;
use workspace::MultiWorkspace;

async fn setup(
    cx: &mut TestAppContext,
    files: serde_json::Value,
    code: &str,
) -> (VisualTestContext, Entity<Workspace>, Entity<FindDialog>) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
    });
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
    dialog.update(&mut cx, |dialog, cx| {
        assert_eq!(dialog.results.rows.len(), 3);
        assert_eq!(
            dialog
                .replacement_preview
                .as_ref()
                .map(|(_, new)| new.as_ref()),
            Some("part1")
        );
        dialog.toggle_excluded(1, cx);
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
    dialog.update(&mut cx, |dialog, cx| dialog.toggle_excluded(1, cx));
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
    dialog.update(&mut cx, |dialog, cx| {
        assert_eq!(dialog.results.hits.len(), 8192);
        for index in (0..8192).step_by(2) {
            dialog.toggle_excluded(index, cx);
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
