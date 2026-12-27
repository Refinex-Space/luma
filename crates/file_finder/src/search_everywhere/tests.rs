use std::time::Duration;

use gpui::{Modifiers, TestAppContext, VisualTestContext, px, size};
use serde_json::json;
use util::{path, rel_path::rel_path};
use workspace::MultiWorkspace;

use super::*;

async fn setup(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
    let state = crate::file_finder_tests::init_test(cx);
    cx.update(|cx| {
        init_search_everywhere(cx, |action, _| match action.name() {
            "editor::SelectAll" => Some("编辑器：全选  editor: select all".into()),
            "search::FindClass" => Some("搜索：查找类  search: find class".into()),
            "search::FindFile" => Some("搜索：查找文件  search: find file".into()),
            _ => None,
        });
        let keymap = if cfg!(target_os = "macos") {
            "keymaps/default-macos.json"
        } else if cfg!(target_os = "windows") {
            "keymaps/default-windows.json"
        } else {
            "keymaps/default-linux.json"
        };
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx)
            .expect("default bindings");
        cx.bind_keys(bindings);
    });
    state
        .fs
        .as_fake()
        .insert_tree(
            path!("/workspace"),
            json!({
                "src": {
                    "search.rs": "pub struct Search;\nfn search_name() {}\n",
                    "shipment.rs": "pub struct Shipment;\nfn send_goods() {}\n// struct ShipmentComment;\n",
                    "reader.rs": "line one\nline two\nthird\n",
                },
                "notes.txt": "old\nneedle needle\n",
                ".git": {},
                ".gitignore": "hidden.txt",
                "hidden.txt": "also needle"
            }),
        )
        .await;
    let project = Project::test(state.fs.clone(), [path!("/workspace").as_ref()], cx).await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    let worktree_id = workspace.read_with(cx, |workspace, cx| {
        workspace
            .worktrees(cx)
            .next()
            .expect("project")
            .read(cx)
            .id()
    });
    for path in ["notes.txt", "src/search.rs"] {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path(path).into(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .expect("opened a recent file");
    }
    cx.run_until_parked();
    (workspace, cx)
}

fn modal(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Entity<SearchEverywhere> {
    workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_modal::<SearchEverywhere>(cx)
            .expect("search everywhere modal")
    })
}

fn settle(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
}

fn selection(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Range<Point> {
    let editor = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor")
    });
    editor.update(cx, |editor, cx| {
        let selection = editor
            .selections
            .all_adjusted(&editor.display_snapshot(cx))
            .into_iter()
            .next()
            .expect("editor selection");
        selection.start..selection.end
    })
}

#[gpui::test]
async fn tabs_preserve_input_and_navigate_recent_files(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::SearchEverywhere);
    let modal = modal(&workspace, cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.tab, Tab::All);
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("notes.txt")
        );
    });
    cx.simulate_keystrokes("down");
    modal.read_with(cx, |modal, _| assert_eq!(modal.selected, 1));
    cx.simulate_keystrokes("up tab");
    cx.simulate_input("Sea");
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.tab, Tab::Classes);
        assert_eq!(modal.hits.len(), 1);
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("Search")
        );
    });
    cx.simulate_keystrokes("tab");
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.tab, Tab::Files);
        assert_eq!(modal.query, "Sea");
    });
    cx.simulate_resize(size(px(420.), px(480.)));
    cx.run_until_parked();
    let tab = cx
        .debug_bounds("search-everywhere-tab-3")
        .expect("symbols tab");
    let bounds = cx.debug_bounds("search-everywhere").expect("modal");
    assert!(bounds.contains(&tab.center()));
    cx.simulate_click(tab.center(), Modifiers::none());
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.tab, Tab::Symbols);
        assert_eq!(modal.query, "Sea");
        assert!(modal.hits.iter().any(|hit| hit.title == "search_name"));
        assert!(modal.hits.iter().any(|hit| hit.title == "Search"));
    });
    cx.simulate_keystrokes("shift-tab escape");
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none())
    });
}

#[gpui::test]
async fn fuzzy_file_position_opens_in_right_split(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindFile);
    cx.simulate_input("src/rdr:2:3");
    settle(cx);
    let modal = modal(&workspace, cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.hits.len(), 1);
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("reader.rs")
        );
    });
    cx.simulate_keystrokes("alt-p");
    modal.read_with(cx, |modal, _| assert!(modal.preview.is_some()));
    cx.simulate_keystrokes("alt-enter");
    settle(cx);
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 2);
        assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
    });
    assert_eq!(
        selection(&workspace, cx),
        Point::new(1, 2)..Point::new(1, 2)
    );
}

#[gpui::test]
async fn all_combines_real_providers_and_keeps_explicit_selection(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::SearchEverywhere);
    cx.simulate_input("search");
    let modal = modal(&workspace, cx);
    let chosen = modal.update_in(cx, |modal, window, cx| {
        let index = modal
            .hits
            .iter()
            .position(|hit| hit.tab == Tab::Actions)
            .expect("commands available before text scan");
        modal.select(index, window, cx);
        modal.hits.get(index).expect("selected hit").key()
    });
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert!(!modal.search.pending());
        for &source in Tab::TABS.iter().skip(1) {
            assert!(
                modal.hits.iter().any(|hit| hit.tab == source),
                "missing {source:?}"
            );
        }
        assert_eq!(modal.hits.get(modal.selected).map(Hit::key), Some(chosen));
    });
    cx.dispatch_action(search::FindSymbol);
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.tab, Tab::Symbols);
        assert_eq!(modal.query, "search");
    });
    cx.dispatch_action(search::FindClass);
    settle(cx);
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(
        selection(&workspace, cx),
        Point::new(0, 11)..Point::new(0, 17)
    );
}

#[gpui::test]
async fn slash_executes_bilingual_command_in_original_editor(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    for query in ["/全选", "/select all"] {
        cx.dispatch_action(search::SearchEverywhere);
        cx.simulate_input(query);
        settle(cx);
        let modal = modal(&workspace, cx);
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.hits.len(), 1);
            assert_eq!(
                modal.hits.first().map(|hit| hit.location.as_str()),
                Some("editor::SelectAll")
            );
        });
        cx.simulate_keystrokes("enter");
        settle(cx);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
        });
        assert_eq!(
            selection(&workspace, cx),
            Point::new(0, 0)..Point::new(2, 0)
        );
    }
}

#[gpui::test(iterations = 3)]
async fn text_results_cancel_and_follow_edits(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindText);
    cx.simulate_input("old");
    let modal = modal(&workspace, cx);
    let old = modal.read_with(cx, |modal, _| modal.search.cancelled.clone());
    modal.update_in(cx, |modal, window, cx| {
        modal
            .input
            .update(cx, |input, cx| input.set_text("needle", window, cx));
    });
    settle(cx);
    assert!(old.load(Ordering::Acquire));
    modal.update_in(cx, |modal, window, cx| {
        let count = modal.search.completed;
        modal.receive(&old, Vec::new(), true, window, cx);
        assert_eq!(modal.search.completed, count);
        assert_eq!(modal.hits.len(), 2);
        assert!(modal.hits.iter().all(|hit| hit.title == "needle needle"));
    });
    cx.simulate_keystrokes("alt-n");
    settle(cx);
    modal.read_with(cx, |modal, _| assert_eq!(modal.hits.len(), 3));
    cx.simulate_keystrokes("alt-n");
    settle(cx);
    cx.simulate_keystrokes("down");
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.selected, 1);
        assert!(
            modal
                .hits
                .get(1)
                .is_some_and(|hit| hit.location.ends_with("notes.txt:2:8"))
        );
    });
    let buffer = modal.read_with(cx, |modal, _| {
        match &modal.hits.first().expect("match").target {
            Target::Buffer { buffer, .. } => buffer.clone(),
            _ => panic!("expected text result"),
        }
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "inserted\n")], None, cx);
    });
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(
        selection(&workspace, cx),
        Point::new(2, 7)..Point::new(2, 13)
    );
}

#[gpui::test]
async fn source_filters_do_not_leak_classes_into_symbols(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::SearchEverywhere);
    cx.simulate_input("Search");
    let modal = modal(&workspace, cx);
    modal.update_in(cx, |modal, window, cx| {
        modal
            .filters
            .disabled
            .extend([Tab::Classes, Tab::Files, Tab::Actions, Tab::Text]);
        modal.refresh(window, cx);
    });
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.hits.len(), 1);
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("search_name")
        );
    });
}

#[gpui::test]
async fn escape_cancels_deferred_confirmation(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindText);
    let modal = modal(&workspace, cx);
    cx.simulate_input("needle");
    let token = modal.read_with(cx, |modal, _| modal.search.cancelled.clone());
    cx.simulate_keystrokes("enter escape");
    settle(cx);
    assert!(token.load(Ordering::Acquire));
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
        assert_eq!(
            workspace
                .active_project_path(cx)
                .expect("current file")
                .path
                .file_name(),
            Some("search.rs")
        );
    });
}

#[gpui::test]
async fn regex_error_and_dense_unicode_line_are_bounded(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let editor = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor")
    });
    editor.update_in(cx, |editor, window, cx| {
        editor.set_text("测试🙂 ".repeat(2_000), window, cx)
    });
    cx.dispatch_action(search::FindText);
    let modal = modal(&workspace, cx);
    modal.update(cx, |modal, _| modal.filters.regex = true);
    cx.simulate_input("[");
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert!(modal.error.is_some());
        assert!(modal.hits.is_empty());
    });
    modal.update_in(cx, |modal, window, cx| {
        modal
            .input
            .update(cx, |input, cx| input.set_text("测试.", window, cx));
    });
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert!(modal.error.is_none());
        assert!(modal.truncated);
        assert_eq!(modal.hits.len(), 300);
        assert!(modal.hits.iter().all(|hit| {
            hit.title.len() < 200
                && hit.positions.len() == 3
                && hit
                    .positions
                    .iter()
                    .all(|position| hit.title.is_char_boundary(*position))
        }));
    });
}

#[test]
fn file_line_and_range_syntax() {
    for (input, row, column) in [
        ("file.rs:2:5", 2, Some(5)),
        ("file.rs#L3", 3, None),
        ("file.rs(7,9)", 7, Some(9)),
    ] {
        let query = file_query(input);
        assert_eq!(query.path_query(), "file.rs");
        assert_eq!(query.path_position.row, Some(row));
        assert_eq!(query.path_position.column, column);
    }
    assert_eq!(file_query("file.rs#L2-L5").line_range, Some(2..=5));
}

#[gpui::test]
async fn pasted_absolute_path_is_not_a_slash_command(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::SearchEverywhere);
    cx.simulate_input(path!("/workspace/src/reader.rs#L3"));
    settle(cx);
    let modal = modal(&workspace, cx);
    modal.read_with(cx, |modal, _| {
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("reader.rs")
        );
    });
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(
        selection(&workspace, cx),
        Point::new(2, 0)..Point::new(2, 0)
    );
}

#[gpui::test]
async fn incremental_file_matching_ignores_cancelled_batches(cx: &mut TestAppContext) {
    let state = crate::file_finder_tests::init_test(cx);
    cx.update(|cx| init_search_everywhere(cx, |_, _| None));
    let files = (0..2_000)
        .map(|index| (format!("Reader{index:04}.rs"), json!("")))
        .collect::<serde_json::Map<_, _>>();
    state
        .fs
        .as_fake()
        .insert_tree(path!("/many"), serde_json::Value::Object(files))
        .await;
    let project = Project::test(state.fs.clone(), [path!("/many").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    cx.run_until_parked();
    cx.dispatch_action(search::FindFile);
    let modal = modal(&workspace, cx);
    cx.simulate_input("R");
    modal.read_with(cx, |modal, _| assert_eq!(modal.hits.len(), 300));
    modal.update_in(cx, |modal, window, cx| {
        for query in ["reader0", "reader01", "Reader19", "Reader197", "Rdr1978"] {
            modal.query = query.to_owned();
            modal.refresh(window, cx);
        }
    });
    settle(cx);
    modal.read_with(cx, |modal, _| {
        assert!(!modal.search.pending());
        assert_eq!(modal.hits.len(), 1);
        assert_eq!(
            modal.hits.first().map(|hit| hit.title.as_str()),
            Some("Reader1978.rs")
        );
    });
}

#[gpui::test]
async fn history_restores_queries_and_mouse_opens_a_result(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindFile);
    cx.simulate_input("reader.rs:2");
    cx.simulate_keystrokes("escape");
    cx.dispatch_action(search::SearchEverywhere);
    let modal = modal(&workspace, cx);
    modal.read_with(cx, |modal, cx| {
        assert!(
            modal
                .history
                .read(cx)
                .iter()
                .any(|(tab, query)| *tab == Tab::Files && query == "reader.rs:2")
        );
    });
    let history = cx.debug_bounds("ICON-Clock").expect("history button");
    cx.simulate_click(history.center(), Modifiers::none());
    cx.run_until_parked();
    let entry = cx
        .debug_bounds("MENU_ITEM-reader.rs:2")
        .expect("search history entry");
    cx.simulate_click(entry.center(), Modifiers::none());
    settle(cx);
    modal.read_with(cx, |modal, _| assert_eq!(modal.query, "reader.rs:2"));
    let row = cx
        .debug_bounds("search-everywhere-row-0")
        .expect("file result");
    cx.simulate_click(row.center(), Modifiers::none());
    settle(cx);
    assert_eq!(
        selection(&workspace, cx),
        Point::new(1, 0)..Point::new(1, 0)
    );
}

#[gpui::test]
async fn double_shift_toggles_scope_in_the_open_modal(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.simulate_keystrokes("shift shift");
    let search = modal(&workspace, cx);
    cx.simulate_input("hidden.txt");
    settle(cx);
    search.read_with(cx, |search, _| {
        assert!(!search.filters.include_external);
        assert!(
            !search
                .hits
                .iter()
                .any(|hit| hit.tab == Tab::Files && hit.title == "hidden.txt")
        );
        assert!(search.hits.iter().any(|hit| hit.tab == Tab::Text
            && hit.title == "hidden.txt"
            && hit.location.ends_with(".gitignore:1:1")));
    });
    cx.simulate_keystrokes("shift shift");
    settle(cx);
    assert_eq!(search, modal(&workspace, cx));
    search.read_with(cx, |search, _| {
        assert_eq!(search.query, "hidden.txt");
        assert!(search.filters.include_external);
        assert!(
            search
                .hits
                .iter()
                .any(|hit| hit.tab == Tab::Files && hit.title == "hidden.txt")
        );
    });
    cx.dispatch_action(search::FindFile);
    cx.simulate_keystrokes("shift shift");
    settle(cx);
    search.read_with(cx, |search, _| {
        assert_eq!(search.tab, Tab::Files);
        assert!(!search.filters.include_external);
        assert!(search.hits.is_empty());
    });
}

#[gpui::test]
async fn unopened_declarations_are_searchable_without_a_server(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    let panel = modal(&workspace, cx);
    panel.read_with(cx, |panel, _| {
        assert_eq!(panel.hits.len(), 1);
        assert_eq!(
            panel.hits.first().map(|hit| hit.title.as_str()),
            Some("Shipment")
        );
    });
    cx.simulate_keystrokes("enter");
    settle(cx);
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .active_project_path(cx)
                .expect("selected class")
                .path
                .as_unix_str(),
            "src/shipment.rs"
        );
    });
}
