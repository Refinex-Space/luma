use std::path::Path;

use gpui::{Entity, TestAppContext, VisualTestContext};
use project::{FS_WATCH_LATENCY, RemoveOptions};
use serde_json::json;
use util::{path, rel_path::rel_path};
use workspace::{AppState, CloseActiveItem, MultiWorkspace, Pane, SplitDirection};

use super::*;

async fn setup(
    cx: &mut TestAppContext,
) -> (Arc<AppState>, Entity<Workspace>, &mut VisualTestContext) {
    let state = crate::file_finder_tests::init_test(cx);
    crate::file_finder_tests::bind_default_keymap(cx);
    state
        .fs
        .as_fake()
        .insert_tree(
            path!("/project"),
            json!({
                "left": { "note.txt": "start\nfirst marker\nsecond marker\nlast\n" },
                "right": { "note.txt": "other\n" },
                "unvisited.txt": "hidden",
                "origin.txt": "original\n"
            }),
        )
        .await;
    let project = Project::test(state.fs.clone(), [path!("/project").as_ref()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    (state, workspace, cx)
}

async fn open(
    workspace: &Entity<Workspace>,
    path: &str,
    cx: &mut VisualTestContext,
) -> Entity<Editor> {
    let item = workspace
        .update_in(cx, |workspace, window, cx| {
            let worktree_id = workspace.worktrees(cx).next().expect("root").read(cx).id();
            workspace.open_path(
                ProjectPath {
                    worktree_id,
                    path: rel_path(path).into(),
                },
                Some(workspace.active_pane().downgrade()),
                true,
                window,
                cx,
            )
        })
        .await
        .expect("open file");
    cx.run_until_parked();
    item.downcast::<Editor>().expect("editor")
}

fn picker(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Entity<Picker<RecentPicker>> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.active_modal(cx).expect("recent picker")
    })
}

fn cursor(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> (String, Point) {
    let (name, editor) = workspace.read_with(cx, |workspace, cx| {
        let path = workspace.active_project_path(cx).expect("active file");
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor");
        (path.path.as_unix_str().to_owned(), editor)
    });
    let point = editor.update(cx, |editor, cx| {
        editor
            .selections
            .newest::<Point>(&editor.display_snapshot(cx))
            .head()
    });
    (name, point)
}

fn record(editor: &Entity<Editor>, point: Point, cx: &mut VisualTestContext) {
    editor.update_in(cx, |editor, window, cx| {
        editor.go_to_singleton_buffer_point_silently(point, window, cx);
        editor.create_nav_history_entry(cx);
    });
}

async fn travel(workspace: &Entity<Workspace>, back: bool, cx: &mut VisualTestContext) {
    workspace
        .update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().downgrade();
            if back {
                workspace.go_back(pane, window, cx)
            } else {
                workspace.go_forward(pane, window, cx)
            }
        })
        .await
        .expect("history navigation");
    cx.run_until_parked();
}

#[gpui::test]
async fn recent_files_search_only_visited_paths_and_restore_focus(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    let left = open(&workspace, "left/note.txt", cx).await;
    let right = open(&workspace, "right/note.txt", cx).await;
    cx.simulate_accessibility_activation();
    cx.dispatch_action(RecentFiles);
    cx.run_until_parked();
    picker(&workspace, cx).read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 2);
        assert_eq!(
            picker.delegate.row(0).expect("left").directory,
            "project/left/"
        );
    });
    cx.update(|window, _| {
        let tree = window.debug_a11y_tree_json().expect("history tree");
        let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
        assert!(
            tree["nodes"]
                .as_object()
                .expect("nodes")
                .values()
                .any(|node| {
                    node["aria"]["role"] == "ListBoxOption"
                        && node["aria"]["label"]
                            .as_str()
                            .is_some_and(|label| label.contains("left/note.txt"))
                })
        );
    });
    cx.simulate_input("unvisited");
    cx.run_until_parked();
    picker(&workspace, cx).read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 0));
    cx.simulate_keystrokes("enter escape");
    cx.run_until_parked();
    cx.update(|window, cx| assert!(right.focus_handle(cx).is_focused(window)));
    cx.dispatch_action(RecentFiles);
    cx.simulate_input("left/note");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|window, cx| assert!(left.focus_handle(cx).is_focused(window)));
    assert_eq!(cursor(&workspace, cx).0, "left/note.txt");
}

#[gpui::test]
async fn recent_shortcuts_switch_modes_and_toggle_edits_in_place(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    let editor = open(&workspace, "left/note.txt", cx).await;
    record(&editor, Point::new(1, 1), cx);
    let (files, locations) = if cfg!(target_os = "macos") {
        ("cmd-e", "cmd-shift-e")
    } else {
        ("ctrl-e", "ctrl-shift-e")
    };
    cx.simulate_keystrokes(files);
    let history = picker(&workspace, cx);
    for (shortcut, mode, edited) in [
        (files, Mode::Files, true),
        (locations, Mode::Locations, false),
        (locations, Mode::Locations, true),
        (files, Mode::Files, false),
    ] {
        cx.simulate_keystrokes(shortcut);
        assert_eq!(picker(&workspace, cx), history);
        history.read_with(cx, |picker, _| {
            assert!(picker.delegate.mode == mode);
            assert_eq!(picker.delegate.edited, edited);
            assert_eq!(picker.delegate.match_count(), usize::from(!edited));
        });
    }
    cx.simulate_keystrokes("escape");
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    cx.simulate_keystrokes(locations);
    picker(&workspace, cx).read_with(cx, |picker, _| {
        assert!(picker.delegate.mode == Mode::Locations)
    });
}

#[gpui::test]
async fn recent_locations_keep_distinct_columns_and_restore_back_forward(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    let editor = open(&workspace, "left/note.txt", cx).await;
    for point in [
        Point::new(1, 2),
        Point::new(1, 5),
        Point::new(2, 3),
        Point::new(1, 5),
    ] {
        record(&editor, point, cx);
    }
    editor.update_in(cx, |editor, window, cx| {
        editor.go_to_singleton_buffer_point_silently(Point::new(3, 1), window, cx);
    });
    cx.dispatch_action(RecentLocations);
    picker(&workspace, cx).read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 3);
        assert_eq!(
            picker.delegate.row(0).expect("newest").point,
            Some(Point::new(1, 5))
        );
    });
    cx.simulate_input("second marker");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).1, Point::new(2, 3));
    travel(&workspace, true, cx).await;
    assert_eq!(cursor(&workspace, cx).1, Point::new(3, 1));
    travel(&workspace, false, cx).await;
    assert_eq!(cursor(&workspace, cx).1, Point::new(2, 3));
}

#[gpui::test]
async fn recent_locations_reopen_in_the_original_pane_and_return(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "right/note.txt", cx).await;
    let editor = open(&workspace, "left/note.txt", cx).await;
    record(&editor, Point::new(1, 3), cx);
    drop(editor);
    cx.dispatch_action(CloseActiveItem::default());
    cx.run_until_parked();
    let (left, right): (Entity<Pane>, Entity<Pane>) =
        workspace.update_in(cx, |workspace, window, cx| {
            let left = workspace.active_pane().clone();
            let right = workspace.split_pane(left.clone(), SplitDirection::Right, window, cx);
            (left, right)
        });
    cx.run_until_parked();
    open(&workspace, "origin.txt", cx).await;
    cx.dispatch_action(RecentLocations);
    cx.simulate_input("left/note.txt:2:4");
    picker(&workspace, cx).read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 1));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        cursor(&workspace, cx),
        ("left/note.txt".into(), Point::new(1, 3))
    );
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.active_pane(), &left)
    });
    travel(&workspace, true, cx).await;
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.active_pane(), &right)
    });
    travel(&workspace, false, cx).await;
    assert_eq!(
        cursor(&workspace, cx),
        ("left/note.txt".into(), Point::new(1, 3))
    );
}

#[gpui::test]
async fn recent_locations_resolve_moving_anchors_and_real_edits(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    let editor = open(&workspace, "left/note.txt", cx).await;
    record(&editor, Point::new(2, 4), cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.go_to_singleton_buffer_point_silently(Point::zero(), window, cx);
    });
    cx.simulate_input("added");
    cx.simulate_input("\n");
    cx.run_until_parked();
    cx.dispatch_action(RecentLocations);
    cx.simulate_input("second marker");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).1, Point::new(3, 4));
    cx.dispatch_action(RecentLocations);
    cx.dispatch_action(RecentLocations);
    picker(&workspace, cx).read_with(cx, |picker, _| {
        assert!(picker.delegate.edited);
        assert_eq!(picker.delegate.match_count(), 2);
        assert_eq!(
            picker.delegate.row(0).expect("newline").point,
            Some(Point::new(1, 0))
        );
        assert_eq!(
            picker.delegate.row(1).expect("insert").point,
            Some(Point::new(0, 5))
        );
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).1, Point::new(1, 0));
}

#[gpui::test]
async fn recent_files_remove_deleted_targets_during_filtering(cx: &mut TestAppContext) {
    let (state, workspace, cx) = setup(cx).await;
    open(&workspace, "left/note.txt", cx).await;
    cx.dispatch_action(CloseActiveItem::default());
    cx.run_until_parked();
    open(&workspace, "origin.txt", cx).await;
    cx.dispatch_action(RecentFiles);
    cx.simulate_input("left");
    picker(&workspace, cx).read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 1));
    state
        .fs
        .remove_file(
            Path::new(path!("/project/left/note.txt")),
            RemoveOptions::default(),
        )
        .await
        .expect("remove file");
    cx.executor().advance_clock(FS_WATCH_LATENCY);
    cx.run_until_parked();
    picker(&workspace, cx).read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 0));
    cx.simulate_keystrokes("enter escape");
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
}

fn restrict_right_note(path: &ProjectPath, cx: &mut VisualTestContext) {
    use settings::{LocalSettingsKind, LocalSettingsPath};
    assert_eq!(path.path.as_unix_str(), "right/note.txt");
    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    path.worktree_id,
                    LocalSettingsPath::InWorktree(rel_path("right").into()),
                    LocalSettingsKind::Settings,
                    Some(r#"{"private_files":["**/note.txt"]}"#),
                    cx,
                )
                .expect("restrict one directory");
        });
    });
    cx.run_until_parked();
}

async fn pointer_release_after_revocation(button: gpui::MouseButton, cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "left/note.txt", cx).await;
    open(&workspace, "right/note.txt", cx).await;
    open(&workspace, "origin.txt", cx).await;
    cx.dispatch_action(RecentLocations);
    cx.run_until_parked();
    let history = picker(&workspace, cx);
    let removed = history.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 2);
        picker
            .delegate
            .row(0)
            .expect("original row")
            .target
            .path
            .clone()
    });
    let position = cx
        .debug_bounds("recent-row-0")
        .expect("original row")
        .center();
    cx.simulate_mouse_down(position, button, gpui::Modifiers::none());
    restrict_right_note(&removed, cx);
    history.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 1);
        assert_eq!(
            picker.delegate.row(0).expect("replacement").directory,
            "project/left/"
        );
        assert!(picker.delegate.selected.is_none());
    });
    assert!(
        cx.debug_bounds("recent-row-0")
            .expect("replacement row")
            .contains(&position)
    );
    cx.simulate_mouse_up(position, button, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        cursor(&workspace, cx).0,
        "origin.txt",
        "release opened the replacement"
    );
    assert_eq!(picker(&workspace, cx), history);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
    cx.simulate_mouse_down(position, button, gpui::Modifiers::none());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("recent-row-0")
            .expect("same row")
            .contains(&position)
    );
    cx.simulate_mouse_up(position, button, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "left/note.txt", "fresh click");
}

#[gpui::test]
async fn recent_locations_pointer_release_after_revocation(cx: &mut TestAppContext) {
    pointer_release_after_revocation(gpui::MouseButton::Left, cx).await;
}

#[gpui::test]
async fn recent_locations_pointer_release_after_revocation_right_button(cx: &mut TestAppContext) {
    pointer_release_after_revocation(gpui::MouseButton::Right, cx).await;
}

#[gpui::test]
async fn recent_locations_pointer_release_before_repaint_rechecks_the_query(
    cx: &mut TestAppContext,
) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "left/note.txt", cx).await;
    open(&workspace, "right/note.txt", cx).await;
    open(&workspace, "origin.txt", cx).await;
    cx.dispatch_action(RecentLocations);
    let history = picker(&workspace, cx);
    let position = cx
        .debug_bounds("recent-row-0")
        .expect("original row")
        .center();
    cx.simulate_mouse_down(position, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.update(|window, cx| {
        history.update(cx, |picker, cx| {
            assert_eq!(
                picker.delegate.row(0).expect("original").directory,
                "project/right/"
            );
            picker.set_query("left", window, cx);
            picker.refresh(window, cx);
            assert_eq!(
                picker.delegate.row(0).expect("new result").directory,
                "project/left/"
            );
        });
        // The old row's listeners are still mounted during this update.
        window.dispatch_event(
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position,
                button: gpui::MouseButton::Left,
                modifiers: gpui::Modifiers::none(),
                click_count: 1,
            }),
            cx,
        );
        assert!(history.read(cx).delegate.opening.is_none());
    });
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "left/note.txt");
}

#[gpui::test]
async fn recent_locations_revocation_does_not_confirm_a_neighbor(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "left/note.txt", cx).await;
    open(&workspace, "right/note.txt", cx).await;
    open(&workspace, "origin.txt", cx).await;
    cx.dispatch_action(RecentLocations);
    let history = picker(&workspace, cx);
    let path = history.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 2);
        picker
            .delegate
            .row(0)
            .expect("selected")
            .target
            .path
            .clone()
    });
    restrict_right_note(&path, cx);
    history.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 1);
        assert_eq!(
            picker.delegate.row(0).expect("remaining").directory,
            "project/left/"
        );
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "left/note.txt");
}

#[gpui::test]
async fn recent_files_cancel_while_opening_a_closed_file(cx: &mut TestAppContext) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "origin.txt", cx).await;
    open(&workspace, "left/note.txt", cx).await;
    cx.dispatch_action(CloseActiveItem::default());
    cx.run_until_parked();
    cx.dispatch_action(RecentFiles);
    let history = picker(&workspace, cx);
    history.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.delegate.row(0).expect("closed").title, "note.txt");
        picker.delegate.confirm(false, window, cx);
        assert!(picker.delegate.opening.is_some());
        picker.cancel(&menu::Cancel, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(cursor(&workspace, cx).0, "origin.txt");
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<Editor>(cx).count(), 1);
        assert!(workspace.active_modal::<Picker<RecentPicker>>(cx).is_none());
    });
}

#[gpui::test]
async fn recent_files_click_edit_filter_and_choose_a_row_in_a_narrow_window(
    cx: &mut TestAppContext,
) {
    let (_state, workspace, cx) = setup(cx).await;
    let edited = open(&workspace, "left/note.txt", cx).await;
    cx.simulate_input("edit");
    open(&workspace, "right/note.txt", cx).await;
    cx.simulate_resize(gpui::size(px(420.), px(480.)));
    cx.dispatch_action(RecentFiles);
    cx.run_until_parked();
    let toggle = cx.debug_bounds("recent-edits-filter").expect("filter");
    assert!(toggle.left() > px(0.) && toggle.right() <= px(420.));
    cx.simulate_click(toggle.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    picker(&workspace, cx).read_with(cx, |picker, _| {
        assert!(picker.delegate.edited);
        assert_eq!(picker.delegate.match_count(), 1);
        assert_eq!(
            picker.delegate.row(0).expect("edited").directory,
            "project/left/"
        );
    });
    let row = cx.debug_bounds("recent-row-0").expect("edited row");
    assert!(row.left() > px(0.) && row.right() <= px(420.));
    cx.simulate_click(row.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    cx.update(|window, cx| assert!(edited.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn recent_files_distinguish_identical_root_and_file_names(cx: &mut TestAppContext) {
    let state = crate::file_finder_tests::init_test(cx);
    let roots = [path!("/first/root"), path!("/second/root")];
    for root in roots {
        state
            .fs
            .as_fake()
            .insert_tree(root, json!({ "note.txt": "text" }))
            .await;
    }
    let project = Project::test(state.fs.clone(), roots.map(Path::new), cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let roots = workspace.read_with(cx, |workspace, cx| {
        workspace
            .worktrees(cx)
            .map(|root| root.read(cx).id())
            .collect::<Vec<_>>()
    });
    for worktree_id in roots {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("note.txt").into(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .expect("open same-named file");
    }
    cx.dispatch_action(RecentFiles);
    let history = picker(&workspace, cx);
    let target = history.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.match_count(), 2);
        assert_ne!(
            picker.delegate.row(0).expect("first").directory,
            picker.delegate.row(1).expect("second").directory
        );
        picker
            .delegate
            .row(0)
            .expect("inactive file")
            .directory
            .clone()
    });
    let expected = match target.as_str() {
        "first/root/" => path!("/first/root/note.txt"),
        "second/root/" => path!("/second/root/note.txt"),
        other => panic!("unexpected root label {other}"),
    };
    cx.simulate_input(&target);
    history.read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 1));
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<Picker<RecentPicker>>(cx).is_none());
        let path = workspace.active_project_path(cx).expect("selected");
        assert_eq!(
            workspace
                .project()
                .read(cx)
                .absolute_path(&path, cx)
                .as_deref(),
            Some(Path::new(expected))
        );
    });
}

#[gpui::test]
async fn recent_locations_do_not_preview_buffers_retained_outside_the_workspace(
    cx: &mut TestAppContext,
) {
    let (_state, workspace, cx) = setup(cx).await;
    open(&workspace, "origin.txt", cx).await;
    let editor = open(&workspace, "left/note.txt", cx).await;
    record(&editor, Point::new(2, 2), cx);
    let buffer = editor.read_with(cx, |editor, cx| {
        editor.buffer().read(cx).as_singleton().expect("buffer")
    });
    drop(editor);
    cx.dispatch_action(CloseActiveItem::default());
    cx.run_until_parked();
    cx.dispatch_action(RecentLocations);
    let history = picker(&workspace, cx);
    history.read_with(cx, |picker, cx| {
        assert!(buffer.read(cx).file().is_some());
        let row = picker.delegate.row(0).expect("closed file");
        assert_eq!(row.title, "note.txt:3:3");
        assert!(row.preview.is_empty());
    });
    cx.simulate_input("second marker");
    history.read_with(cx, |picker, _| assert_eq!(picker.delegate.match_count(), 0));
}
