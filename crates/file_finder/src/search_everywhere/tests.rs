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
            "editor::ToggleCodeActions" => {
                Some("编辑器：切换代码操作  editor: toggle code actions".into())
            }
            "search::FindClass" => Some("搜索：查找类  search: find class".into()),
            "search::FindFile" => Some("搜索：查找文件  search: find file".into()),
            "zed::OpenSettings" => Some("打开设置  open settings".into()),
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

fn capture_keybindings(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<Vec<ChangeKeybinding>> {
    let focus = cx.update(|window, cx| window.focused(cx).expect("original editor"));
    let requests = cx.new(|_| Vec::new());
    workspace.update(cx, |workspace, cx| {
        let requests = requests.clone();
        workspace.register_action(move |workspace, request: &ChangeKeybinding, window, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
            assert!(focus.is_focused(window));
            requests.update(cx, |requests, _| requests.push(request.clone()));
        });
        cx.notify();
    });
    cx.run_until_parked();
    requests
}

#[gpui::test]
async fn edited_source_invalidates_search_action_even_when_editor_is_reachable(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let requests = capture_keybindings(&workspace, cx);
    let editor = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("source editor")
    });
    cx.dispatch_action(search::SearchEverywhere);
    cx.simulate_input("/全选");
    settle(cx);
    let picker = modal(&workspace, cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 1);
        assert_eq!(
            picker.hits.first().expect("action").location,
            "editor::SelectAll"
        );
    });
    let buffer = editor.read_with(cx, |editor, cx| {
        editor
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("source buffer")
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(11..17, "Renamed")], None, cx);
        assert!(buffer.is_dirty());
    });
    settle(cx);
    cx.update(|window, cx| {
        assert!(window.is_action_available_in(
            &editor::actions::SelectAll,
            &editor.focus_handle(cx),
            cx,
        ));
    });
    let original_selection = selection(&workspace, cx);
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(selection(&workspace, cx), original_selection);
    assert_eq!(modal(&workspace, cx), picker);
    cx.simulate_keystrokes("alt-enter");
    settle(cx);
    requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
    assert_eq!(modal(&workspace, cx), picker);
}

#[gpui::test]
async fn edits_during_search_dismissal_cancel_both_action_dispatches(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let requests = capture_keybindings(&workspace, cx);
    let (focus, buffer) = workspace.read_with(cx, |workspace, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("source editor");
        let buffer = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("source buffer");
        (editor.focus_handle(cx), buffer)
    });
    let original_selection = selection(&workspace, cx);
    for secondary in [true, false] {
        cx.dispatch_action(search::FindAction);
        cx.simulate_input("select all");
        settle(cx);
        modal(&workspace, cx).update_in(cx, |picker, window, cx| {
            picker.confirm(secondary, window, cx);
            assert!(focus.is_focused(window));
            buffer.update(cx, |buffer, cx| {
                let end = buffer.len();
                buffer.edit([(end..end, "// another edit\n")], None, cx);
            });
        });
        settle(cx);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
        });
        assert_eq!(selection(&workspace, cx), original_selection);
        requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
    }
}

#[gpui::test]
async fn read_only_search_action_explains_why_it_can_only_be_rebound(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let requests = capture_keybindings(&workspace, cx);
    let editor = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("source editor")
    });
    editor.update(cx, |editor, cx| {
        editor.set_read_only(true);
        cx.notify();
    });
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let action = editor::actions::ToggleCodeActions::default();
    let reason = ui::t("This tab is read-only");
    let disabled = workspace::ActionAvailability::Disabled(reason);
    let check = cx.update(|window, cx| {
        let focus = editor.focus_handle(cx);
        assert!(focus.is_focused(window));
        assert!(window.is_action_available_in(&action, &focus, cx));
        let check = editor.read(cx).capture_action_check(editor.downgrade(), cx);
        assert_eq!(check(&action, cx), disabled, "before opening the search");
        check
    });
    cx.dispatch_action(search::FindAction);
    cx.simulate_input("toggle code actions");
    settle(cx);
    let picker = modal(&workspace, cx);
    cx.update(|window, cx| {
        let context = &picker.read(cx).action_context;
        assert!(context.focus == editor.focus_handle(cx));
        assert!(context.focus.is_rendered(window));
        assert!(window.is_action_available_in(&action, &context.focus, cx));
        assert_eq!(editor.read(cx).action_availability(&action, cx), disabled);
        assert_eq!(
            check(&action, cx),
            disabled,
            "editor check after opening the search"
        );
        assert!(context.is_current(&action, window, cx));
        assert_eq!(
            context.unavailable_reason(&action, window, cx),
            Some(reason)
        );
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
        let nodes = tree["nodes"].as_object().expect("tree nodes");
        for (role, label) in [
            ("ListBoxOption", "editor::ToggleCodeActions"),
            ("Button", ui::t("Run")),
        ] {
            let node = nodes
                .values()
                .find(|node| {
                    node["aria"]["role"] == role
                        && node["aria"]["label"]
                            .as_str()
                            .is_some_and(|name| name.ends_with(label))
                })
                .expect("disabled operation");
            assert_eq!(node["aria"]["description"], reason);
        }
    });
    let row = cx
        .debug_bounds("search-everywhere-row-0")
        .expect("code actions");
    cx.simulate_click(row.center(), Modifiers::none());
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(modal(&workspace, cx), picker);
    requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
    cx.simulate_keystrokes("alt-enter");
    settle(cx);
    requests.read_with(cx, |requests, _| {
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests.first().expect("shortcut target").action,
            "editor::ToggleCodeActions"
        );
    });
}

#[gpui::test]
async fn secondary_confirm_changes_keybinding_without_running_action(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let original_selection = selection(&workspace, cx);
    let requests = capture_keybindings(&workspace, cx);
    cx.update(|_, cx| {
        // The action and chord agree across contexts, but only the editor is focused.
        cx.bind_keys(
            ["Editor", "DatabaseGrid && !Editor", "Terminal"].map(|context| {
                gpui::KeyBinding::new("ctrl-f12", editor::actions::SelectAll, Some(context))
            }),
        );
    });

    for (index, query) in ["/全选", "select all"].into_iter().enumerate() {
        if query.starts_with('/') {
            cx.dispatch_action(search::SearchEverywhere);
        } else {
            cx.dispatch_action(search::FindAction);
        }
        cx.simulate_input(query);
        settle(cx);
        let picker = modal(&workspace, cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.hits.len(), 1);
            assert_eq!(
                picker.hits.first().map(|hit| hit.location.as_str()),
                Some("editor::SelectAll")
            );
        });
        if index == 0 {
            cx.simulate_keystrokes("alt-enter");
        } else {
            let row = cx.debug_bounds("search-everywhere-row-0").expect("action");
            cx.simulate_click(row.center(), Modifiers::alt());
        }
        settle(cx);
        assert_eq!(selection(&workspace, cx), original_selection);
        requests.read_with(cx, |requests, _| {
            assert_eq!(requests.len(), index + 1);
            let request = requests.last().expect("change existing shortcut");
            assert_eq!(request.action, "editor::SelectAll");
            let binding = request.binding.as_ref().expect("original shortcut");
            assert_eq!(binding.context.as_deref(), Some("Editor"));
            assert_eq!(binding.keystrokes.first().expect("key").key(), "f12");
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
            assert_eq!(workspace.panes().len(), 1);
        });
    }
}

#[gpui::test]
async fn action_footer_uses_search_shortcuts_and_runs_once(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let requests = capture_keybindings(&workspace, cx);
    let executions = cx.new(|_| 0);
    workspace.update(cx, |workspace, cx| {
        let executions = executions.clone();
        workspace.register_action(move |workspace, _: &zed_actions::OpenSettings, _, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
            executions.update(cx, |count, _| *count += 1);
        });
        cx.clear_key_bindings();
        let context = Some("SearchEverywhere > Editor");
        cx.bind_keys([
            gpui::KeyBinding::new("f8", menu::Confirm, context),
            gpui::KeyBinding::new("f9", menu::SecondaryConfirm, context),
            gpui::KeyBinding::new("f10", zed_actions::OpenSettings, context),
        ]);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_resize(size(px(420.), px(480.)));

    for (index, shortcut) in ["KEY_BINDING-f9", "KEY_BINDING-f8"].into_iter().enumerate() {
        cx.dispatch_action(search::FindAction);
        cx.simulate_input("settings");
        settle(cx);
        assert!(cx.debug_bounds("KEY_BINDING-f10").is_none());
        let button = cx.debug_bounds(shortcut).expect("search shortcut");
        let dialog = cx.debug_bounds("search-everywhere").expect("modal");
        assert!(dialog.contains(&button.center()));
        cx.simulate_click(button.center(), Modifiers::none());
        settle(cx);
        executions.read_with(cx, |count, _| assert_eq!(*count, index));
        requests.read_with(cx, |requests, _| {
            assert_eq!(requests.len(), 1);
            let request = requests.first().expect("add new shortcut");
            assert_eq!(request.action, "zed::OpenSettings");
            assert!(request.binding.is_none());
        });
    }

    cx.dispatch_action(search::FindAction);
    cx.simulate_input("打开设置");
    settle(cx);
    modal(&workspace, cx).update_in(cx, |picker, window, cx| {
        picker.confirm(false, window, cx);
        picker.confirm(false, window, cx);
    });
    settle(cx);
    executions.read_with(cx, |count, _| assert_eq!(*count, 2));
}

#[gpui::test]
async fn deferred_action_confirm_only_applies_to_the_current_query(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let original_selection = selection(&workspace, cx);
    let requests = capture_keybindings(&workspace, cx);
    cx.dispatch_action(search::FindAction);
    cx.simulate_input("find file");
    settle(cx);
    let picker = modal(&workspace, cx);
    picker.update_in(cx, |picker, window, cx| {
        picker.refresh(window, cx);
        assert!(picker.hits.is_empty() && picker.search.pending());
        picker.confirm(true, window, cx);
        picker
            .input
            .update(cx, |input, cx| input.set_text("全选", window, cx));
    });
    settle(cx);
    requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
    assert_eq!(picker, modal(&workspace, cx));
    picker.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.query, "全选");
        picker.refresh(window, cx);
        assert!(picker.hits.is_empty() && picker.search.pending());
        picker.confirm(true, window, cx);
        picker.confirm(true, window, cx);
    });
    settle(cx);
    assert_eq!(selection(&workspace, cx), original_selection);
    requests.read_with(cx, |requests, _| {
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests.first().expect("current request").action,
            "editor::SelectAll"
        );
    });
}

#[gpui::test]
async fn action_dispatch_rechecks_bindings_and_focus_after_dismissal(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let original_selection = selection(&workspace, cx);
    let requests = capture_keybindings(&workspace, cx);
    for secondary in [true, false] {
        cx.dispatch_action(search::FindAction);
        cx.simulate_input("select all");
        settle(cx);
        modal(&workspace, cx).update_in(cx, |picker, window, cx| {
            picker.confirm(secondary, window, cx);
            assert!(picker.action_context.focus.is_focused(window));
            if secondary {
                cx.clear_key_bindings();
            } else {
                window.blur(cx);
            }
        });
        settle(cx);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<SearchEverywhere>(cx).is_none());
        });
        requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
        assert_eq!(selection(&workspace, cx), original_selection);
    }
}

#[gpui::test]
async fn actions_hidden_during_dismissal_are_neither_executed_nor_rebound(cx: &mut TestAppContext) {
    struct Hidden;
    impl gpui::Global for Hidden {}

    let (workspace, cx) = setup(cx).await;
    let original_selection = selection(&workspace, cx);
    let requests = capture_keybindings(&workspace, cx);
    for secondary in [true, false] {
        cx.dispatch_action(search::FindAction);
        cx.simulate_input("select all");
        settle(cx);
        modal(&workspace, cx).update_in(cx, |picker, window, cx| {
            picker.command_name =
                |action, cx| (!cx.has_global::<Hidden>()).then(|| action.name().into());
            picker.confirm(secondary, window, cx);
            assert!(picker.action_context.focus.is_focused(window));
            cx.set_global(Hidden);
        });
        settle(cx);
        requests.read_with(cx, |requests, _| assert!(requests.is_empty()));
        assert_eq!(selection(&workspace, cx), original_selection);
        cx.update(|_, cx| cx.remove_global::<Hidden>());
    }
}

#[gpui::test]
async fn unavailable_keybinding_or_original_focus_keeps_search_open(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let original_selection = selection(&workspace, cx);
    cx.dispatch_action(search::FindAction);
    cx.simulate_input("select all");
    settle(cx);
    let picker = modal(&workspace, cx);
    cx.simulate_keystrokes("alt-enter");
    assert_eq!(picker, modal(&workspace, cx));
    picker.update(cx, |picker, cx| {
        assert!(picker.search.unassignable_action.is_some());
        picker.action_context.focus = cx.focus_handle();
        cx.notify();
    });
    cx.simulate_keystrokes("enter alt-enter");
    settle(cx);
    assert_eq!(picker, modal(&workspace, cx));
    assert_eq!(selection(&workspace, cx), original_selection);
    picker.update_in(cx, |picker, window, cx| {
        assert!(!picker.action_context.focus.is_rendered(window));
        assert!(picker.focus_handle(cx).is_focused(window));
        let index = picker.search.unassignable_action.expect("action");
        assert!(picker.current_action(index, window, cx).is_none());
    });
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
        modal.receive(&old, Vec::new(), Batch::Complete, window, cx);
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
                .queries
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JumpPhase {
    Opening,
    Selecting,
}

thread_local! {
    static PAUSED_JUMP: std::cell::RefCell<Option<(JumpPhase, futures::channel::oneshot::Receiver<()>)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) async fn before_jump_phase(phase: JumpPhase) {
    let pause = PAUSED_JUMP.with_borrow_mut(|slot| slot.take_if(|(waiting, _)| *waiting == phase));
    if let Some((_, resume)) = pause {
        resume.await.expect("release paused navigation");
    }
}

#[gpui::test]
async fn indexed_jump_rechecks_identity_before_open_and_before_selection(cx: &mut TestAppContext) {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Change {
        Reload,
        LineEnding,
        UnsavedRename,
        Language,
        Manifest,
        Worktree,
    }

    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(cx, |project, _| project.fs().as_fake());
    let directory = std::path::Path::new(path!("/second"));
    let original = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("initial editor")
    });
    let initial_selection = selection(&workspace, cx);
    for phase in [JumpPhase::Opening, JumpPhase::Selecting] {
        for change in [
            Change::Reload,
            Change::LineEnding,
            Change::UnsavedRename,
            Change::Language,
            Change::Manifest,
            Change::Worktree,
        ] {
            fs.insert_tree(directory, json!({"other.rs": "pub struct Shipment;\n"}))
                .await;
            let tree = project
                .update(cx, |project, cx| {
                    project.create_worktree(directory, true, cx)
                })
                .await
                .expect("second root");
            let root = tree.read_with(cx, |tree, _| tree.id());
            let path = ProjectPath {
                worktree_id: root,
                path: rel_path("other.rs").into(),
            };
            settle(cx);
            cx.dispatch_action(search::FindClass);
            cx.simulate_input("Shipment");
            settle(cx);
            modal(&workspace,cx).update(cx,|picker,_|{
                assert!(picker.hits.iter().filter(|hit|hit.title=="Shipment").count() >= 2, "same name in both roots");
                picker.selected = picker.hits.iter().position(|hit|matches!(&hit.target,Target::Indexed(symbol, _) if symbol.symbol.path==path && symbol.symbol.name=="Shipment")).expect("indexed target");
            });
            let (release, gate) = futures::channel::oneshot::channel();
            PAUSED_JUMP.with_borrow_mut(|slot| assert!(slot.replace((phase, gate)).is_none()));
            cx.dispatch_action(menu::Confirm);
            cx.run_until_parked();
            assert!(
                PAUSED_JUMP.with_borrow(|slot| slot.is_none()),
                "jump must reach {phase:?}"
            );
            assert_eq!(
                project.read_with(cx, |project, cx| project
                    .get_open_buffer(&path, cx)
                    .is_some()),
                phase == JumpPhase::Selecting
            );

            let mut current_root = root;
            let buffer = project
                .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
                .await
                .expect("target buffer");
            match change {
                Change::Reload => {
                    fs.insert_file(
                        &directory.join("other.rs"),
                        b"// moved\npub struct Shipment;\n".to_vec(),
                    )
                    .await;
                    settle(cx);
                    assert!(
                        buffer.read_with(cx, |buffer, _| buffer.text().starts_with("// moved")
                            && !buffer.is_dirty())
                    );
                }
                Change::LineEnding => buffer.update(cx, |buffer, cx| {
                    buffer.set_line_ending(language::LineEnding::Windows, cx)
                }),
                Change::UnsavedRename => buffer.update(cx, |buffer, cx| {
                    buffer.edit([(11..19, "Renamed")], None, cx);
                    assert!(buffer.is_dirty());
                }),
                Change::Language => buffer.update(cx, |buffer, cx| buffer.set_language(None, cx)),
                Change::Manifest => {
                    fs.insert_file(
                        &directory.join("Cargo.toml"),
                        b"[features]\nserver = []\n".to_vec(),
                    )
                    .await;
                    settle(cx);
                }
                Change::Worktree => {
                    project.update(cx, |project, cx| project.remove_worktree(root, cx));
                    let replacement = project
                        .update(cx, |project, cx| {
                            project.create_worktree(directory, true, cx)
                        })
                        .await
                        .expect("replacement");
                    current_root = replacement.read_with(cx, |tree, _| tree.id());
                    assert_ne!(current_root, root);
                }
            }
            release.send(()).expect("waiting request");
            settle(cx);
            let selected = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<Editor>(cx)
                    .expect("active editor")
            });
            if selected == original {
                assert_eq!(selection(&workspace, cx), initial_selection);
            } else {
                assert_eq!(phase, JumpPhase::Opening);
                assert!(
                    matches!(change, Change::Reload | Change::LineEnding),
                    "{change:?}"
                );
                assert_eq!(
                    workspace.read_with(cx, |workspace, cx| workspace.active_project_path(cx)),
                    Some(path)
                );
                let row = u32::from(change == Change::Reload);
                assert_eq!(
                    selection(&workspace, cx),
                    Point::new(row, 11)..Point::new(row, 19)
                );
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.activate_item(&original, true, true, window, cx)
                });
            }
            project.update(cx, |project, cx| project.remove_worktree(current_root, cx));
            settle(cx);
        }
    }
}

thread_local! {
    static JUMP: std::cell::RefCell<Option<Jump>> = const { std::cell::RefCell::new(None) };
}

struct Jump {
    last: std::time::Instant,
    steps: Vec<(&'static str, Duration)>,
}

pub(super) fn jump_step(phase: &'static str) {
    JUMP.with_borrow_mut(|slot| {
        if let Some(jump) = slot {
            let now = std::time::Instant::now();
            jump.steps.push((phase, now - jump.last));
            jump.last = now;
        }
    });
}

#[gpui::test]
#[ignore = "requires an isolated Luma source snapshot"]
async fn benchmark_workspace_symbols(cx: &mut TestAppContext) {
    use language::{Language, LanguageConfig, LanguageMatcher, tree_sitter_typescript};
    use std::{path::PathBuf, sync::Arc, time::Instant};
    let root = PathBuf::from(
        std::env::var_os("LUMA_SYMBOL_BENCH_ROOT").expect("set LUMA_SYMBOL_BENCH_ROOT"),
    );
    assert!(
        root.is_absolute()
            && root
                .join("crates/file_finder/src/search_everywhere.rs")
                .is_file()
    );
    let process = Instant::now();
    let _state = crate::file_finder_tests::init_test(cx);
    eprintln!(
        "STAGE init_ms={:.3}",
        process.elapsed().as_secs_f64() * 1000.
    );
    let cache = std::env::var_os("LUMA_SYMBOL_BENCH_CACHE").map(PathBuf::from);
    cx.update(|cx| {
        register_search(
            cx,
            |_, _| None,
            move |project, cx| match cache.as_ref() {
                Some(dir) => cx.new(|cx| SymbolIndex::test_with_cache(project, dir.clone(), cx)),
                None => SymbolIndex::shared(project, cx),
            },
        )
    });
    cx.background_executor.allow_parking();
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(0)
        });
    });
    let fs = project::RealFs::new(None, cx.background_executor.clone());
    let started = Instant::now();
    let project = Project::test(fs, [root.as_path()], cx).await;
    project.read_with(cx, |project, cx| {
        project.languages().add(language::rust_lang());
        // The native probe also indexes .ts and .tsx files in the mixed snapshot.
        for (name, suffix, grammar, outline) in [
            (
                "TypeScript",
                "ts",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                include_str!("../../../grammars/src/typescript/outline.scm"),
            ),
            (
                "TSX",
                "tsx",
                tree_sitter_typescript::LANGUAGE_TSX,
                include_str!("../../../grammars/src/tsx/outline.scm"),
            ),
        ] {
            project.languages().add(Arc::new(
                Language::new(
                    LanguageConfig {
                        name: name.into(),
                        matcher: Arc::new(LanguageMatcher {
                            path_suffixes: vec![suffix.into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(grammar.into()),
                )
                .with_outline_query(outline)
                .expect("symbol outline query"),
            ));
        }
        let count: usize = project
            .visible_worktrees(cx)
            .map(|tree| tree.read(cx).snapshot().files(false, 0).count())
            .sum();
        assert!(count > 2_000, "only {count} source files scanned");
        eprintln!(
            "SYMBOL scan={:.2}ms files={count}",
            started.elapsed().as_secs_f64() * 1000.
        );
    });
    let window_start = Instant::now();
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    eprintln!(
        "STAGE window_ms={:.3}",
        window_start.elapsed().as_secs_f64() * 1000.
    );
    let started = Instant::now();
    cx.dispatch_action(search::FindClass);
    let picker = modal(&workspace, cx);
    let index = picker.read_with(cx, |picker, _| picker.index.clone());
    let mut matched = false;
    let _matches = cx.cx.update(|cx| {
        cx.observe(&picker, move |picker, cx| {
            let modal = picker.read(cx);
            if !matched && modal.hits.iter().any(|hit| matches!(&hit.target,Target::Indexed(symbol, _) if symbol.symbol.name=="BufferSearchBar" && symbol.symbol.path.path.as_unix_str()=="crates/search/src/buffer_search.rs")) {
                eprintln!(
                    "SYMBOL first_target_ms={:.2} building={}",
                    started.elapsed().as_secs_f64() * 1000.,
                    modal.index.read(cx).progress().building
                );
                matched = true;
            }
        })
    });
    let mut first = true;
    let mut published = false;
    let _subscription = picker.update(cx, |_, cx| {
        cx.observe(&index, move |_, index, cx| {
            let progress = index.read(cx).progress();
            if progress.declarations > 0 && first {
                eprintln!(
                    "SYMBOL first_segment_ms={:.2} records={}",
                    started.elapsed().as_secs_f64() * 1000.,
                    progress.declarations
                );
                first = false;
            }
            if !published
                && progress.total > 0
                && progress.parsed + progress.reused == progress.total
            {
                eprintln!(
                    "SYMBOL published_ms={:.3} building={}",
                    started.elapsed().as_secs_f64() * 1000.,
                    progress.building
                );
                published = true;
            }
        })
    });
    cx.simulate_input("BSB");
    settle(cx);
    let progress = index.read_with(cx, |index, _| index.progress());
    eprintln!("SYMBOL index={progress:?}");
    assert!(!progress.building && progress.declarations > 10_000 && progress.skipped == 0);
    eprintln!(
        "SYMBOL initial={:.2}ms",
        started.elapsed().as_secs_f64() * 1000.
    );
    eprintln!(
        "STAGE ready_ms={:.3}",
        process.elapsed().as_secs_f64() * 1000.
    );
    let project_search = "crates/search/src/project_search.rs";
    let find_dialog = "crates/search/src/find_in_files.rs";
    let mut queries = vec![
        (
            Tab::Classes,
            "BSB",
            "BufferSearchBar",
            "crates/search/src/buffer_search.rs",
        ),
        (
            Tab::Classes,
            "ProjectSearchView",
            "ProjectSearchView",
            project_search,
        ),
        (Tab::Classes, "FindDialog", "FindDialog", find_dialog),
        (
            Tab::Symbols,
            "FindDialog::focus_next",
            "focus_next",
            find_dialog,
        ),
        (
            Tab::Symbols,
            "Project::open_buffer",
            "open_buffer",
            "crates/project/src/project.rs",
        ),
        (Tab::Classes, "PSV", "ProjectSearchView", project_search),
    ];
    if root.join("intellij-community").is_dir() {
        queries.push((
            Tab::Classes,
            "com.intellij.psi.PsiElement",
            "PsiElement",
            "intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java",
        ));
    }
    // Navigation starts with the last query. Both entry points must open
    // ProjectPanel before a previous jump can populate the buffer store.
    queries.push((
        Tab::Classes,
        "ProjectPanel",
        "ProjectPanel",
        "crates/project_panel/src/project_panel.rs",
    ));
    for &(tab, query, expected, path) in &queries {
        for round in 0..3 {
            let tick = Instant::now();
            picker.update_in(cx, |picker, window, cx| {
                picker.switch_to(tab, window, cx);
                picker
                    .input
                    .update(cx, |editor, cx| editor.set_text(query, window, cx));
            });
            settle(cx);
            picker.read_with(cx, |picker, cx| {
                let rank = picker.hits.iter().position(|hit| {
                    matches!(&hit.target, Target::Indexed(symbol, _)
                        if symbol.symbol.name == expected && symbol.symbol.path.path.as_unix_str() == path)
                }).map(|rank| rank + 1);
                let open = project.read(cx).opened_buffers(cx).len();
                eprintln!("SYMBOL query={query} round={round} wall_ms={:.3} results={} expected_rank={rank:?} buffers={open}",
                    tick.elapsed().as_secs_f64() * 1000., picker.hits.len());
                assert!(!picker.search.pending(), "query still pending: {query}");
                assert_eq!(open, 0);
                assert_eq!(rank, Some(1), "{query}, leading names: {:?}", picker.hits.iter().take(6).map(|hit| &hit.title).collect::<Vec<_>>());
            });
        }
    }
    // Finish the unopened-file measurements before any navigation creates a buffer.
    drop(picker);
    let rounds = std::env::var("LUMA_JUMP_ROUNDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 20);
    for (ordinal, (tab, query, expected, path)) in queries
        .iter()
        .copied()
        .rev()
        .cycle()
        .take(queries.len() * rounds)
        .enumerate()
    {
        let preparing = Instant::now();
        if ordinal != 0 {
            if tab == Tab::Classes {
                cx.dispatch_action(search::FindClass);
            } else {
                cx.dispatch_action(search::FindSymbol);
            }
            modal(&workspace, cx).update_in(cx, |picker, window, cx| {
                picker
                    .input
                    .update(cx, |editor, cx| editor.set_text(query, window, cx));
            });
            settle(cx);
        }
        let preparing_ms = preparing.elapsed().as_secs_f64() * 1000.;
        let (resident, existing, bytes) = workspace.read_with(cx, |workspace, cx| {
            let project = project.read(cx);
            let path = project
                .find_project_path(root.join(path), cx)
                .expect("benchmark path");
            let buffer = project.get_open_buffer(&path, cx);
            let existing = buffer.as_ref().is_some_and(|buffer| {
                workspace
                    .items_of_type::<Editor>(cx)
                    .any(|editor| editor.read(cx).active_buffer(cx).as_ref() == Some(buffer))
            });
            (
                buffer.is_some(),
                existing,
                project
                    .entry_for_path(&path, cx)
                    .expect("benchmark entry")
                    .size,
            )
        });
        let jump = Instant::now();
        JUMP.set(Some(Jump {
            last: jump,
            steps: Vec::with_capacity(6),
        }));
        cx.dispatch_action(menu::Confirm);
        settle(cx);
        jump_step("drain");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        jump_step("draw");
        let stages = JUMP.take().expect("collect navigation stages");
        let editor = workspace.read_with(cx, |workspace, cx| {
            let selected = workspace.active_project_path(cx).expect("selected file");
            assert_eq!(selected.path.as_unix_str(), path);
            workspace
                .active_item_as::<Editor>(cx)
                .expect("opened declaration")
        });
        let range = editor.update(cx, |editor, cx| {
            use editor::MultiBufferOffset;
            let selection = editor.selections.newest_anchor();
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let selected: String = snapshot
                .text_for_range(selection.start..selection.end)
                .collect();
            assert_eq!(selected, expected);
            let selection = editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx));
            selection.start.0..selection.end.0
        });
        let elapsed = jump.elapsed().as_secs_f64() * 1000.;
        let stages = stages
            .steps
            .iter()
            .map(|(name, duration)| format!("{name}_ms={:.3}", duration.as_secs_f64() * 1000.))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            stages.contains("select_ms="),
            "expected an indexed jump: {stages}"
        );
        if ordinal == 0 {
            assert!(!resident && !existing);
            let source = std::fs::read_to_string(root.join(path)).expect("reference source");
            let start = source
                .find("pub struct ProjectPanel {")
                .expect("type definition")
                + "pub struct ".len();
            assert_eq!(range, start..start + expected.len());
            if progress.parsed == 0 {
                assert!(stages.contains("resolve_ms="), "{stages}");
            }
        }
        eprintln!(
            "SYMBOL jump_ms={elapsed:.3} query={query} path={path} round={} resident={resident} editor={existing} bytes={bytes} prepare_ms={preparing_ms:.3} {stages} selected={range:?}",
            ordinal / queries.len()
        );
    }
    cx.background_executor.forbid_parking();
}

#[gpui::test]
async fn index_handles_short_names_and_qualified_members_without_opening_files(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(cx, |project, _| project.fs().as_fake());
    let mut files = serde_json::Map::new();
    for number in 0..320 {
        files.insert(
            format!("noise-{number:03}.rs"),
            json!("// RemoteCacheStore\nfn unrelated() {}"),
        );
    }
    files.insert(
        "z.rs".to_string(),
        json!("// 中文\r\npub struct RemoteCacheStore;\r\nimpl RemoteCacheStore { fn invalidate(&self) {} }"),
    );
    files.insert(
        "other.rs".to_string(),
        json!("struct Another; impl Another { fn invalidate(&self) {} }"),
    );
    fs.insert_tree(path!("/workspace/other"), serde_json::Value::Object(files))
        .await;
    let before = project.read_with(cx, |project, cx| project.opened_buffers(cx).len());
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("RCS");
    settle(cx);
    let picker = modal(&workspace, cx);
    picker.read_with(cx, |picker, cx| {
        assert!(!picker.index.read(cx).progress().building);
        assert_eq!(
            picker.hits.first().expect("abbreviation").title,
            "RemoteCacheStore"
        );
        assert_eq!(project.read(cx).opened_buffers(cx).len(), before);
    });
    cx.dispatch_action(search::FindSymbol);
    picker.update_in(cx, |picker, window, cx| {
        picker.input.update(cx, |editor, cx| {
            editor.set_text("RemoteCacheStore::invalidate", window, cx)
        })
    });
    settle(cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 1);
        let matched = picker.hits.first().expect("qualified member");
        assert!(matched.detail.contains("RemoteCacheStore"));
        assert!(matched.location.ends_with("z.rs:3"));
    });
    cx.dispatch_action(menu::SecondaryConfirm);
    settle(cx);
    let editor = workspace.read_with(cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 2);
        workspace.active_item_as::<Editor>(cx).expect("editor")
    });
    editor.read_with(cx, |editor, cx| {
        let selected = editor.selections.newest_anchor();
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        assert_eq!(
            snapshot
                .text_for_range(selected.start..selected.end)
                .collect::<String>(),
            "invalidate"
        );
    });
}

#[gpui::test]
async fn complete_capital_initials_beat_partial_prefixes_in_class_search(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let fs = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().as_fake()
    });
    fs.insert_file(
        path!("/workspace/src/names.rs"),
        b"struct BsbOption; struct BufferSearchBar; struct BufferSearchBarFactory;".to_vec(),
    )
    .await;
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("BSB");
    settle(cx);
    let picker = modal(&workspace, cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 3);
        assert_eq!(
            picker.hits.first().expect("initials").title,
            "BufferSearchBar"
        );
    });
    fs.insert_file(path!("/workspace/src/exact.rs"), b"struct BSB;".to_vec())
        .await;
    settle(cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.first().expect("exact").title, "BSB");
    });
}

#[gpui::test]
async fn dirty_removal_masks_disk_and_restores_live_results(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let buffer = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor")
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("single file")
    });
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Search");
    settle(cx);
    let picker = modal(&workspace, cx);
    assert!(picker.read_with(cx, |picker, _| {
        picker.hits.iter().any(|hit| hit.title == "Search")
    }));
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("// struct Search;\n", cx);
    });
    settle(cx);
    assert!(picker.read_with(cx, |picker, _| picker.hits.is_empty()));
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("struct SearchRenamed;", cx);
    });
    settle(cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 1);
        assert_eq!(picker.hits.first().expect("live").title, "SearchRenamed");
    });
}

#[gpui::test]
async fn dirty_document_opened_after_the_picker_shadows_disk_until_drop(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    let picker = modal(&workspace, cx);
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let path = picker.read_with(cx, |picker, _| {
        let Target::Indexed(symbol, _) = &picker.hits.first().expect("unopened declaration").target
        else {
            panic!("expected local index")
        };
        symbol.symbol.path.clone()
    });
    assert!(project.read_with(cx, |project, cx| {
        project.get_open_buffer(&path, cx).is_none()
    }));
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
        .await
        .expect("open after query");
    let titles = |cx: &VisualTestContext| {
        picker.read_with(cx, |picker, _| {
            picker
                .hits
                .iter()
                .map(|hit| hit.title.to_string())
                .collect::<Vec<_>>()
        })
    };
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("pub struct ShipmentDraft;", cx)
    });
    settle(cx);
    assert_eq!(titles(cx), ["ShipmentDraft"]);
    buffer.update(cx, |buffer, cx| buffer.set_text("// no declarations", cx));
    settle(cx);
    assert!(titles(cx).is_empty());
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("pub struct ShipmentAgain;", cx)
    });
    settle(cx);
    assert_eq!(titles(cx), ["ShipmentAgain"]);
    let id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    picker.read_with(cx, |picker, _| assert!(picker.documents.contains_key(&id)));
    // GPUI drains entity release callbacks at the end of an app update.
    cx.update(|_, _| drop(buffer));
    settle(cx);
    assert!(project.read_with(cx, |project, cx| {
        project.get_open_buffer(&path, cx).is_none()
    }));
    picker.read_with(cx, |picker, _| assert!(!picker.documents.contains_key(&id)));
    assert_eq!(titles(cx), ["Shipment"]);
    cx.simulate_keystrokes("escape");
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    modal(&workspace, cx).read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 1);
        assert_eq!(picker.hits.first().expect("original").title, "Shipment");
    });
}

#[gpui::test]
async fn index_tracks_rename_delete_and_ignored_entries(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    use project::Fs as _;
    let fs = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().as_fake()
    });
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    let picker = modal(&workspace, cx);
    fs.rename(
        path!("/workspace/src/shipment.rs").as_ref(),
        path!("/workspace/src/renamed.rs").as_ref(),
        Default::default(),
    )
    .await
    .expect("rename");
    settle(cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 1);
        assert!(
            picker
                .hits
                .first()
                .expect("moved")
                .location
                .ends_with("renamed.rs:1")
        );
    });
    fs.remove_file(
        path!("/workspace/src/renamed.rs").as_ref(),
        Default::default(),
    )
    .await
    .expect("delete fixture");
    settle(cx);
    assert!(picker.read_with(cx, |picker, _| picker.hits.is_empty()));
    fs.insert_file(
        path!("/workspace/.gitignore"),
        b"hidden.txt\nprivate.rs\n".to_vec(),
    )
    .await;
    fs.insert_file(path!("/workspace/private.rs"), b"struct Shipment;".to_vec())
        .await;
    settle(cx);
    assert!(picker.read_with(cx, |picker, _| picker.hits.is_empty()));
    cx.dispatch_action(search::ToggleIncludeIgnored);
    settle(cx);
    assert_eq!(picker.read_with(cx, |picker, _| picker.hits.len()), 1);
}

#[gpui::test]
async fn java_types_without_a_server_jump_to_unicode_name(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    let fs = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().as_fake()
    });
    fs.insert_file(
        path!("/workspace/Order.java"),
        "package app;\r\n// class Duplicate {}\r\nclass Order { class 订单 { void refund() {} } }"
            .as_bytes()
            .to_vec(),
    )
    .await;
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("app.Order$订单");
    settle(cx);
    let picker = modal(&workspace, cx);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.first().expect("inner type").title, "订单")
    });
    cx.dispatch_action(menu::Confirm);
    settle(cx);
    let selected = selection(&workspace, cx);
    assert_eq!(selected.start.row, 2);
    assert_eq!(selected.end.column - selected.start.column, 6);
}

#[gpui::test]
async fn same_line_overloads_stay_separate_and_cannot_jump_to_another_overload(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let fs = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().as_fake()
    });
    fs.insert_file(
        path!("/workspace/Api.java"),
        b"class Api { void call(A bc) {} void call(Ab c) {} }".to_vec(),
    )
    .await;
    cx.dispatch_action(search::FindSymbol);
    cx.simulate_input("Api.call");
    settle(cx);
    let picker = modal(&workspace, cx);
    let before = picker.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 2);
        picker
            .hits
            .iter()
            .map(|hit| match &hit.target {
                Target::Indexed(matched, _) => matched.symbol.clone(),
                _ => panic!("expected indexed overload"),
            })
            .collect::<Vec<_>>()
    });
    let newer = cx.new(|cx| Buffer::local("class Api { void call(Ab c) {} }", cx));
    newer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        assert!(
            before
                .first()
                .expect("deleted overload")
                .resolve(&snapshot)
                .expect("resolve")
                .is_none()
        );
        assert_eq!(
            before
                .last()
                .expect("surviving overload")
                .resolve(&snapshot)
                .expect("resolve"),
            Some(17..21)
        );
    });
}

#[gpui::test]
async fn shared_service_keeps_the_correct_root_after_cancel_retry_and_remove(
    cx: &mut TestAppContext,
) {
    use project::lsp_store::SymbolLocation;
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let (fs, origin) = project.read_with(cx, |project, cx| {
        (
            project.fs().as_fake(),
            project
                .visible_worktrees(cx)
                .next()
                .expect("first")
                .read(cx)
                .id(),
        )
    });
    let directory = std::path::Path::new(path!("/second"));
    fs.insert_tree(directory, json!({"other.rs":"struct ServiceResult;"}))
        .await;
    let root = project
        .update(cx, |project, cx| {
            project.create_worktree(directory, true, cx)
        })
        .await
        .expect("root");
    let other = root.read_with(cx, |tree, _| tree.id());
    settle(cx);
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("ServiceResult");
    settle(cx);
    let picker = modal(&workspace, cx);
    let index = picker.read_with(cx, |picker, _| picker.index.clone());
    fs.insert_file(
        path!("/workspace/src/reader.rs"),
        b"pub fn edited() {}".to_vec(),
    )
    .await;
    cx.run_until_parked();
    let versions = index.read_with(cx, |index, _| index.analysis_versions());
    let make_target = |path: SymbolLocation, versions: &AnalysisVersions| {
        Target::Symbol(
            Arc::new(Symbol {
                language_server_name: language::LanguageServerName::new_static("shared"),
                source_worktree_id: origin,
                source_language_server_id: language::LanguageServerId(1),
                path,
                label: language::CodeLabel::plain("ServiceResult".to_string(), None),
                name: "ServiceResult".to_string(),
                kind: language::SymbolKind::Struct,
                range: Default::default(),
                container_name: None,
            }),
            None,
            versions.clone(),
        )
    };
    let result = make_target(
        SymbolLocation::InProject(ProjectPath {
            worktree_id: other,
            path: rel_path("other.rs").into(),
        }),
        &versions,
    );
    let is_current = |target: &Target, cx: &VisualTestContext| {
        project.read_with(cx, |project, cx| target.is_current(project, cx))
    };
    assert!(is_current(&result, cx));
    index.update(cx, |index, cx| {
        let run = index.root_progress(origin).expect("first");
        assert!(index.cancel_root(origin, run.generation, cx));
    });
    settle(cx);
    assert!(
        is_current(&result, cx),
        "unrelated root cancelled a shared server's result"
    );
    index.update(cx, |index, cx| {
        let cancelled = index.root_progress(origin).expect("cancelled");
        assert!(index.retry_root(origin, cancelled.generation, cx));
    });
    settle(cx);
    settle(cx);
    let resumed = picker.read_with(cx, |picker, cx| {
        let index = picker.index.read(cx);
        assert!(!versions.matches(index));
        let resumed = picker
            .search
            .server_versions
            .clone()
            .expect("renewed service query");
        assert!(resumed.matches(index));
        assert!(resumed.is_current(origin, project.read(cx), cx));
        assert!(!picker.search.pending());
        resumed
    });

    project.update(cx, |project, cx| project.remove_worktree(other, cx));
    settle(cx);
    assert!(!is_current(&result, cx));
    let external = |path: std::path::PathBuf, versions: &AnalysisVersions| {
        make_target(
            SymbolLocation::OutsideProject {
                abs_path: path.into(),
                signature: [0; 32],
            },
            versions,
        )
    };
    project.read_with(cx, |project, cx| {
        assert!(
            external(
                std::path::Path::new(path!("/third")).join("lib.rs"),
                &resumed
            )
            .is_current(project, cx)
        );
        assert!(!external(directory.join("other.rs"), &resumed).is_current(project, cx));
    });

    settle(cx);
    picker.update_in(cx, |picker, window, cx| {
        picker.filters.include_external = true;
        let versions = picker
            .search
            .server_versions
            .as_ref()
            .expect("fresh request");
        assert!(versions.matches(index.read(cx)));
        assert!(!resumed.matches(index.read(cx)));
        let cancelled = picker.search.cancelled.clone();
        let hits = [
            ("private", directory.join("other.rs")),
            (
                "library",
                std::path::Path::new(path!("/third")).join("lib.rs"),
            ),
        ]
        .into_iter()
        .map(|(name, path)| Hit {
            tab: Tab::Classes,
            title: name.into(),
            detail: SharedString::default(),
            location: name.into(),
            positions: Vec::new(),
            target: external(path, versions),
            rank: (0, 0),
            symbol_score: 0.,
        })
        .collect();
        picker.receive(&cancelled, hits, Batch::Server, window, cx);
        assert!(picker.hits.iter().any(|hit| hit.title == "library"));
        assert!(
            !picker.hits.iter().any(|hit| hit.title == "private"),
            "a refreshed query exposed a former project file as a library"
        );
    });
}

fn open_symbol_scope(cx: &mut VisualTestContext) {
    let trigger = cx
        .debug_bounds("search-symbol-scope")
        .expect("symbol search scope");
    let dialog = cx.debug_bounds("search-everywhere").expect("dialog");
    assert_eq!(trigger.intersect(&dialog), trigger);
    cx.simulate_click(trigger.center(), Modifiers::none());
    for _ in 0..3 {
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }
}

#[gpui::test]
async fn symbol_scope_limits_before_ranking_and_keeps_removed_roots_closed(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(cx, |project, _| project.fs().as_fake());
    fs.insert_file(
        path!("/workspace/crowded.rs"),
        "pub struct ScopeWitness;\n".repeat(340).into_bytes(),
    )
    .await;
    let folder = std::path::Path::new(path!("/other"));
    fs.insert_tree(folder, json!({"only.rs":"pub struct ScopeWitnessOnly;"}))
        .await;
    let add_root = |cx: &mut VisualTestContext| {
        project.update(cx, |project, cx| project.create_worktree(folder, true, cx))
    };
    let other = add_root(cx).await.expect("second root");
    let other_id = other.read_with(cx, |tree, _| tree.id());
    settle(cx);
    cx.simulate_resize(size(px(460.), px(440.)));
    cx.simulate_accessibility_activation();
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("ScopeWitness");
    settle(cx);
    let dialog = modal(&workspace, cx);
    let previous = dialog.read_with(cx, |picker, _| {
        assert_eq!(picker.hits.len(), 300);
        assert!(picker.hits.iter().all(|hit| hit.title == "ScopeWitness"));
        picker.search.cancelled.clone()
    });
    open_symbol_scope(cx);
    let option = cx.debug_bounds("MENU_ITEM-other").expect("other root");
    cx.simulate_click(option.center(), Modifiers::none());
    settle(cx);
    assert!(previous.load(Ordering::Acquire));
    dialog.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.query, "ScopeWitness");
        assert!(picker.focus_handle(cx).is_focused(window));
        assert_eq!(picker.hits.len(), 1);
        assert!(picker.hits.iter().any(|hit|
            matches!(&hit.target, Target::Indexed(matched, _) if matched.symbol.path.worktree_id == other_id)
            && hit.title == "ScopeWitnessOnly"));
    });
    cx.dispatch_action(search::FindSymbol);
    settle(cx);
    dialog.read_with(cx, |picker, _| assert_eq!(picker.hits.len(), 1));
    cx.dispatch_action(picker::TogglePreview);
    project.update(cx, |project, cx| project.remove_worktree(other_id, cx));
    settle(cx);
    let replacement = add_root(cx).await.expect("replacement root");
    assert_ne!(replacement.read_with(cx, |tree, _| tree.id()), other_id);
    settle(cx);
    dialog.read_with(cx, |picker, _| {
        assert!(picker.hits.is_empty());
        assert!(picker.preview_task.is_none());
        assert!(!picker.search.pending());
    });
    cx.dispatch_action(menu::Confirm);
    settle(cx);
    assert_eq!(modal(&workspace, cx), dialog);
    cx.simulate_keystrokes("alt-n");
    settle(cx);
    dialog.read_with(cx, |picker, _| {
        assert!(picker.filters.include_external);
        assert_eq!(picker.hits.len(), 300);
    });
}

#[gpui::test]
async fn symbol_scope_menu_closes_without_losing_the_query_or_editor_focus(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    cx.simulate_accessibility_activation();
    cx.dispatch_action(search::FindSymbol);
    cx.simulate_input("Shipment");
    settle(cx);
    let dialog = modal(&workspace, cx);
    open_symbol_scope(cx);
    cx.simulate_keystrokes("escape");
    settle(cx);
    assert_eq!(modal(&workspace, cx), dialog);
    dialog.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.query, "Shipment");
        assert!(picker.focus_handle(cx).is_focused(window));
    });
    open_symbol_scope(cx);
    cx.simulate_keystrokes("home down down enter");
    settle(cx);
    dialog.update_in(cx, |picker, window, cx| {
        assert!(picker.focus_handle(cx).is_focused(window));
        assert_eq!(picker.scope().expect("root").label, "workspace");
        let data = window.debug_a11y_tree_json().expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&data).expect("valid tree");
        assert!(
            tree["nodes"]
                .as_object()
                .expect("controls")
                .values()
                .any(|node| {
                    node["aria"]["role"] == "ComboBox"
                        && node["aria"]["label"] == ui::t("Search scope")
                        && node["aria"]["value"] == "workspace"
                })
        );
    });
    cx.dispatch_action(search::FindFile);
    settle(cx);
    assert!(cx.debug_bounds("search-symbol-scope").is_none());
    cx.simulate_keystrokes("alt-n");
    cx.dispatch_action(search::FindClass);
    settle(cx);
    dialog.read_with(cx, |picker, _| {
        assert_eq!(picker.scope().expect("retained root").label, "workspace");
        assert!(!picker.include_external());
    });
    cx.simulate_keystrokes("shift shift");
    settle(cx);
    dialog.read_with(cx, |picker, _| assert!(picker.include_external()));
}

#[gpui::test]
async fn symbol_scope_excludes_nested_owners_and_ignores_other_roots_progress(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(cx, |project, _| project.fs().as_fake());
    let nested = project
        .update(cx, |project, cx| {
            project.create_worktree(std::path::Path::new(path!("/workspace/src")), true, cx)
        })
        .await
        .expect("nested root");
    let nested = nested.read_with(cx, |tree, _| tree.id());
    settle(cx);
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    let dialog = modal(&workspace, cx);
    open_symbol_scope(cx);
    let parent = cx.debug_bounds("MENU_ITEM-workspace").expect("parent root");
    cx.simulate_click(parent.center(), Modifiers::none());
    settle(cx);
    dialog.read_with(cx, |picker, _| {
        assert!(picker.hits.is_empty());
        assert!(picker.scope().is_some());
    });
    open_symbol_scope(cx);
    let child = cx.debug_bounds("MENU_ITEM-src").expect("nested root");
    cx.simulate_click(child.center(), Modifiers::none());
    settle(cx);
    let (release, blocked) = futures::channel::oneshot::channel();
    fs.before_load_bytes(
        path!("/workspace/busy.rs"),
        Box::pin(async move {
            blocked.await.expect("release unrelated root");
        }),
    );
    fs.insert_file(path!("/workspace/busy.rs"), b"struct Busy;".to_vec())
        .await;
    settle(cx);
    settle(cx);
    dialog.read_with(cx, |picker, cx| {
        assert!(picker.index.read(cx).progress().building);
        assert!(!picker.symbol_progress(cx).building);
        assert!(!picker.search.pending());
        assert_eq!(picker.hits.len(), 1);
        assert!(picker.hits.iter().any(|hit|
            matches!(&hit.target, Target::Indexed(matched, _) if matched.symbol.path.worktree_id == nested)));
    });
    release.send(()).expect("finish other root");
    settle(cx);
}

#[derive(Default)]
struct PreviewProbe(AtomicBool);

impl PreviewBackend for PreviewProbe {
    fn update(&self, _: PreviewUpdate, _: &mut Window, _: &mut App) {
        self.0.store(true, Ordering::Release);
    }
    fn render(&self, _: picker::PreviewLayout, _: &mut App) -> gpui::AnyElement {
        gpui::div().into_any_element()
    }
    fn adjust_to_new_size(&self, _: &mut Window, _: &mut App) {}
    fn clear(&self, _: &mut App) {}
}

async fn displaced_symbol(
    cx: &mut TestAppContext,
) -> (
    Entity<SearchEverywhere>,
    project::WorktreeId,
    &mut VisualTestContext,
) {
    use project::lsp_store::SymbolLocation;
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(cx, |project, _| project.fs().as_fake());
    fs.insert_tree(
        path!("/library"),
        json!({"busy.rs":"struct Busy;", "Service.api":"LedgerRemote"}),
    )
    .await;
    fs.before_load_bytes(
        path!("/library/busy.rs"),
        Box::pin(futures::future::pending()),
    );
    let library = project
        .update(cx, |project, cx| {
            project.create_worktree(std::path::Path::new(path!("/library")), true, cx)
        })
        .await
        .expect("library root");
    let root = library.read_with(cx, |tree, _| tree.id());
    let buffer = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<Editor>(cx)
            .expect("source editor")
            .read(cx)
            .active_buffer(cx)
            .expect("source")
    });
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("pub struct Ledger;\n".repeat(300), cx)
    });
    settle(cx);
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Ledger");
    settle(cx);
    let dialog = modal(&workspace, cx);
    dialog.update_in(cx, |picker, window, cx| {
        let versions = picker.index.read(cx).analysis_versions();
        let path = ProjectPath {
            worktree_id: root,
            path: rel_path("Service.api").into(),
        };
        let entry = project
            .read(cx)
            .entry_for_path(&path, cx)
            .expect("service file")
            .clone();
        let symbol = Symbol {
            language_server_name: language::LanguageServerName::new_static("test"),
            source_worktree_id: root,
            source_language_server_id: language::LanguageServerId(10),
            path: SymbolLocation::InProject(path),
            label: language::CodeLabel::plain("LedgerRemote".to_owned(), None),
            name: "LedgerRemote".into(),
            kind: language::SymbolKind::Struct,
            range: Default::default(),
            container_name: None,
        };
        let cancelled = picker.search.cancelled.clone();
        picker.receive(
            &cancelled,
            vec![Hit {
                tab: Tab::Classes,
                title: "LedgerRemote".into(),
                detail: "Service.api".into(),
                location: "Service.api:1".into(),
                positions: vec![],
                rank: (5, 0),
                symbol_score: 0.,
                target: Target::Symbol(Arc::new(symbol), Some(Arc::new(entry)), versions),
            }],
            Batch::Server,
            window,
            cx,
        );
        assert_eq!(picker.search.server_hits.len(), 1);
        assert_eq!(picker.hits.len(), 300);
        assert!(picker.hits.iter().all(|hit| hit.title == "Ledger"));
    });
    (dialog, root, cx)
}

#[gpui::test]
async fn hidden_server_symbol_cannot_return_after_root_cancellation(cx: &mut TestAppContext) {
    let (dialog, root, cx) = displaced_symbol(cx).await;
    dialog.update_in(cx, |picker, window, cx| {
        picker.index.update(cx, |index, cx| {
            let run = index.root_progress(root).expect("pending library");
            assert!(index.cancel_root(root, run.generation, cx));
        });
        let preview = Arc::new(PreviewProbe::default());
        picker.preview = Some(preview.clone());
        picker.merge(Vec::new(), Batch::Index, window, cx);
        assert!(
            !preview.0.load(Ordering::Acquire),
            "stale server result was previewed"
        );
        assert!(picker.hits.is_empty(), "stale server result was displayed");
    });
}

#[gpui::test]
async fn hidden_server_symbol_is_retired_by_an_empty_response(cx: &mut TestAppContext) {
    let (dialog, _, cx) = displaced_symbol(cx).await;
    dialog.update_in(cx, |picker, window, cx| {
        let cancelled = picker.search.cancelled.clone();
        picker.receive(&cancelled, Vec::new(), Batch::Server, window, cx);
        picker.merge(Vec::new(), Batch::Index, window, cx);
        assert!(
            picker.hits.is_empty(),
            "empty response left an old service result"
        );
    });
}

#[gpui::test]
async fn late_service_response_cannot_publish_old_unsaved_declarations(cx: &mut TestAppContext) {
    let (dialog, _, cx) = displaced_symbol(cx).await;
    let (source, service, request) = dialog.read_with(cx, |picker, cx| {
        let project = picker.project.read(cx);
        let path = project
            .find_project_path(path!("/workspace/src/search.rs"), cx)
            .expect("source path");
        let source = project.get_open_buffer(&path, cx).expect("dirty source");
        assert!(source.read(cx).is_dirty());
        (
            source,
            picker.search.server_hits.clone(),
            picker.search.cancelled.clone(),
        )
    });
    source.update(cx, |buffer, cx| buffer.set_text("pub struct Revised;", cx));
    // The provider can finish before the replacement document query runs.
    dialog.update_in(cx, |picker, window, cx| {
        picker.receive(&request, service, Batch::Server, window, cx);
        assert_eq!(
            picker.hits.len(),
            1,
            "service reply restored superseded live declarations"
        );
        assert_eq!(
            picker.hits.first().expect("service result").title,
            "LedgerRemote"
        );
    });
}

#[gpui::test]
async fn index_publications_during_a_match_share_a_single_followup(cx: &mut TestAppContext) {
    let (workspace, cx) = setup(cx).await;
    cx.dispatch_action(search::FindClass);
    cx.simulate_input("Shipment");
    settle(cx);
    let panel = modal(&workspace, cx);
    let (index, before) = panel.read_with(cx, |panel, _| {
        assert!(!panel.search.pending());
        (panel.index.clone(), panel.search.index_generation)
    });
    // Publishing independent segments before the background matcher next
    // runs should not continually cancel the only pending answer.
    for _ in 0..16 {
        index.update(cx, |_, cx| cx.notify());
    }
    settle(cx);
    panel.read_with(cx, |panel, _| {
        assert!(!panel.search.pending());
        assert_eq!(panel.search.index_generation - before, 2);
        assert_eq!(
            panel.hits.first().expect("still available").title,
            "Shipment"
        );
    });
    cx.simulate_keystrokes("enter");
    settle(cx);
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .active_project_path(cx)
                .expect("destination")
                .path
                .as_unix_str(),
            "src/shipment.rs"
        );
    });
}

#[gpui::test]
async fn batched_navigation_obeys_changes_to_nested_policy_before_repainting(
    cx: &mut TestAppContext,
) {
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    let (workspace, cx) = setup(cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let path = project.read_with(cx, |project, cx| {
        project
            .find_project_path(path!("/workspace/src/shipment.rs"), cx)
            .expect("source file")
    });
    for key in ["private_files", "file_scan_exclusions"] {
        cx.update(|_, cx| {
            for restricted in [false, true, false] {
                let content = json!({ (key): ["**/shipment.rs"] }).to_string();
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store
                        .set_local_settings(
                            path.worktree_id,
                            LocalSettingsPath::InWorktree(rel_path("src").into()),
                            LocalSettingsKind::Settings,
                            restricted.then_some(content.as_str()),
                            cx,
                        )
                        .expect("policy");
                });
                let project = project.read(cx);
                for ignored in [false, true] {
                    let batch = project::symbol_index::navigation_scope(project, ignored, cx);
                    assert_eq!(batch(&path), !restricted);
                    assert_eq!(
                        batch(&path),
                        project::symbol_index::can_navigate(project, &path, ignored, cx)
                    );
                }
            }
        });
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
async fn empty_editor_links_open_the_same_search_tabs_and_recent_files_as_the_keymap(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
    pane.update_in(cx, |pane, window, cx| {
        pane.close_all_items(&workspace::pane::CloseAllItems::default(), window, cx)
    })
    .await
    .expect("close both source tabs");
    cx.focus(&pane);
    cx.simulate_resize(size(px(520.), px(450.)));
    settle(cx);
    assert!(cx.debug_bounds("idle-commands").is_none());
    for (name, tab, mac, other) in [
        (
            "idle-find-action",
            Tab::Actions,
            "cmd-shift-a",
            "ctrl-shift-a",
        ),
        ("idle-go-to-file", Tab::Files, "cmd-shift-o", "ctrl-shift-n"),
    ] {
        let row = cx.debug_bounds(name).expect("navigation link");
        assert!(
            cx.debug_bounds("idle-actions")
                .expect("editor")
                .contains(&row.center())
        );
        cx.simulate_click(row.center(), Modifiers::none());
        settle(cx);
        modal(&workspace, cx).read_with(cx, |modal, _| assert_eq!(modal.tab, tab));
        cx.simulate_keystrokes("escape");
        settle(cx);
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            mac
        } else {
            other
        });
        settle(cx);
        modal(&workspace, cx).read_with(cx, |modal, _| assert_eq!(modal.tab, tab));
        cx.simulate_keystrokes("escape");
        settle(cx);
    }
    let recent = cx.debug_bounds("idle-recent").expect("recent files");
    cx.simulate_click(recent.center(), Modifiers::none());
    settle(cx);
    assert!(cx.debug_bounds("recent-edits-filter").is_some());
    assert!(cx.debug_bounds("recent-row-0").is_some());
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert!(workspace.read_with(cx, |workspace, cx| workspace.active_item(cx).is_some()));
}

#[gpui::test]
async fn find_action_history_prioritizes_only_dispatched_actions_in_empty_queries(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = setup(cx).await;
    let open = |cx: &mut VisualTestContext| {
        cx.dispatch_action(search::FindAction);
        settle(cx);
        modal(&workspace, cx)
    };
    let names = |modal: &Entity<SearchEverywhere>, cx: &VisualTestContext| {
        modal.read_with(cx, |modal, _| {
            modal
                .hits
                .iter()
                .map(|hit| hit.location.clone())
                .collect::<Vec<_>>()
        })
    };
    let initial = names(&open(cx), cx);
    assert!(initial.len() > 1);
    assert_ne!(
        initial.first().map(|name| name.as_ref()),
        Some("editor::SelectAll")
    );
    cx.simulate_input("select all");
    settle(cx);
    cx.simulate_keystrokes("escape");
    settle(cx);
    assert_eq!(names(&open(cx), cx), initial);
    cx.simulate_input("select all");
    settle(cx);
    cx.simulate_keystrokes("enter");
    settle(cx);
    let reordered = names(&open(cx), cx);
    assert_eq!(
        reordered.first().map(|name| name.as_ref()),
        Some("editor::SelectAll")
    );
    assert_eq!(reordered.len(), initial.len());
    cx.simulate_input("find file");
    settle(cx);
    assert_eq!(
        names(&modal(&workspace, cx), cx)
            .first()
            .map(|name| name.as_ref()),
        Some("search::FindFile")
    );
    cx.simulate_keystrokes("escape");
    settle(cx);
    for enabled in [false, true] {
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .command_palette
                        .get_or_insert_default()
                        .use_command_history = Some(enabled);
                });
            });
        });
        settle(cx);
        assert_eq!(names(&open(cx), cx), initial);
        cx.simulate_keystrokes("escape");
        settle(cx);
    }

    #[cfg(debug_assertions)]
    {
        open(cx);
        cx.simulate_input("select all");
        settle(cx);
        cx.simulate_keystrokes("enter");
        settle(cx);
        let actions = open(cx);
        assert_eq!(names(&actions, cx), reordered);
        let history = cx.debug_bounds("ICON-Clock").expect("history");
        cx.simulate_click(history.center(), Modifiers::none());
        settle(cx);
        let clear = cx
            .debug_bounds("MENU_ITEM-Clear history")
            .expect("clear history");
        cx.simulate_click(clear.center(), Modifiers::none());
        settle(cx);
        assert_eq!(names(&actions, cx), initial);
        assert!(actions.read_with(cx, |actions, cx| {
            actions.history.read(cx).queries.is_empty()
        }));
    }
}
