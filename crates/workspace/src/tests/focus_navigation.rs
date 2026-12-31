use super::*;

async fn focus_workspace(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
    init_test(cx);
    let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    (workspace, cx)
}

#[gpui::test]
async fn direction_focus_targets_the_empty_split_for_new_files(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let first = workspace.update(cx, |workspace, _| {
        workspace.register_action(|workspace, _: &NewFile, window, cx| {
            let item = cx.new(TestItem::new);
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        });
        workspace.active_pane().clone()
    });
    add_an_item_to_active_pane(cx, &workspace, 1);
    let second = split_pane(cx, &workspace);
    cx.focus(&first);
    cx.run_until_parked();
    cx.dispatch_action(ActivatePaneRight);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert_eq!(workspace.active_pane(), &second);
        assert!(second.focus_handle(cx).is_focused(window));
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel, window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(second.focus_handle(cx).is_focused(window)));
    cx.dispatch_action(NewFile);
    cx.run_until_parked();
    assert_eq!(first.read_with(cx, |pane, _| pane.items_len()), 1);
    assert_eq!(second.read_with(cx, |pane, _| pane.items_len()), 1);
    workspace.update_in(cx, |workspace, window, cx| {
        assert_eq!(workspace.active_pane(), &second);
        assert!(second.read(cx).has_focus(window, cx));
    });
}

#[gpui::test]
async fn direction_focus_skips_temporary_dock_without_changing_intent(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    cx.simulate_resize(size(px(1440.), px(900.)));
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let left = workspace.update_in(cx, |workspace, window, cx| {
        let left = cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Left, 100, cx));
        workspace.add_panel(left.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Left, window, cx);
        let right = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(right, window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        left
    });
    cx.run_until_parked();
    cx.simulate_resize(size(px(860.), px(720.)));
    cx.run_until_parked();
    cx.focus(&editor);
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.left_dock.read(cx).is_open());
        assert!(workspace.left_dock.read(cx).visible_panel().is_none());
        assert!(editor.focus_handle(cx).is_focused(window));
        assert!(
            !workspace
                .focusable_parts(window, cx)
                .iter()
                .any(|part| part.container == workspace.region_focus_handles.left_dock)
        );
    });
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert_eq!(
            workspace
                .left_dock
                .read(cx)
                .visible_panel()
                .map(|panel| panel.panel_id()),
            Some(left.entity_id())
        );
        assert!(left.activation_focus_handle(cx).is_rendered(window));
        assert!(editor.focus_handle(cx).is_focused(window));
        assert!(editor.focus_handle(cx).is_rendered(window));
    });
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(left.activation_focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn toolbar_hide_returns_input_only_when_the_closed_panel_owned_focus(
    cx: &mut TestAppContext,
) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let (panel, other) = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Bottom, 0, cx));
        let other = cx.new(|cx| TestPanel::new(DockPosition::Left, 0, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.add_panel(other.clone(), window, cx);
        (panel, other)
    });
    other.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
    for zoomed in [false, true] {
        panel.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
        if zoomed {
            panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        }
        cx.run_until_parked();
        cx.update(|window, cx| assert!(panel.focus_handle(cx).contains_focused(window, cx)));
        panel.update(cx, |_, cx| cx.emit(PanelEvent::Close));
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.bottom_dock().read(cx).is_open());
            assert!(workspace.zoomed.is_none());
            assert!(
                editor.focus_handle(cx).is_focused(window),
                "zoomed={zoomed}"
            );
        });
    }
    panel.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
    cx.run_until_parked();
    panel.update_in(cx, |_, window, cx| {
        cx.emit(PanelEvent::Close);
        other.focus_handle(cx).focus(window, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn deferred_dock_focus_rechecks_panel_and_source(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let (dock, replacement, other) = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
        let replacement = cx.new(|cx| SecondTestPanel {
            focus_handle: cx.focus_handle(),
            zoomed: false,
        });
        let other = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.add_panel(replacement, window, cx);
        workspace.add_panel(other.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Left, window, cx);
        let dock = workspace.bottom_dock().clone();
        let replacement = dock
            .read(cx)
            .enabled_panel_index(SecondTestPanel::persistent_name(), cx)
            .expect("replacement should be registered");
        panel.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
        (dock, replacement, other)
    });
    cx.run_until_parked();
    cx.focus(&editor);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_pane_in_direction(SplitDirection::Down, window, cx);
        other.focus_handle(cx).focus(window, cx);
    });
    cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
    cx.focus(&editor);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_pane_in_direction(SplitDirection::Down, window, cx);
        dock.update(cx, |dock, cx| dock.activate_panel(replacement, window, cx));
    });
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_pane_in_direction(SplitDirection::Down, window, cx);
        dock.update(cx, |dock, cx| dock.set_open(false, window, cx));
    });
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn modal_focus_returns_to_a_visible_editor_after_panel_closes(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Right, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        panel
    });
    cx.run_until_parked();
    for close in [false, true] {
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(panel.activation_focus_handle(cx).is_focused(window));
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            if close {
                workspace
                    .right_dock
                    .update(cx, |dock, cx| dock.set_open(false, window, cx));
            }
            assert!(workspace.hide_modal(window, cx));
        });
        cx.run_until_parked();
    }
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn modal_focus_does_not_revive_a_dismissed_view(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    cx.focus(&editor);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, TestModal::new);
        assert!(workspace.hide_modal(window, cx));
    });
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn focus_navigation_can_return_to_welcome(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let pane = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel, window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        workspace.active_pane().clone()
    });
    cx.run_until_parked();
    for action in [
        ActivatePaneLeft.boxed_clone(),
        FocusCenterPane.boxed_clone(),
    ] {
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = workspace
                .right_dock
                .read(cx)
                .visible_panel()
                .expect("open right dock");
            panel.activation_focus_handle(cx).focus(window, cx);
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(pane.focus_handle(cx).contains_focused(window, cx));
            assert!(
                !pane.focus_handle(cx).is_focused(window),
                "welcome takes focus"
            );
        });
    }
}

#[gpui::test]
async fn focus_navigation_excludes_regions_behind_zoom(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        panel
    });
    cx.run_until_parked();
    panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        assert!(panel.focus_handle(cx).is_rendered(window));
        assert!(
            !workspace
                .focusable_parts(window, cx)
                .iter()
                .any(|part| part.container == workspace.region_focus_handles.editor)
        );
    });
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(panel.focus_handle(cx).is_focused(window)));
    cx.dispatch_action(FocusPreviousPart);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window
                .focused(cx)
                .is_some_and(|handle| handle.is_rendered(window))
        );
        assert!(!editor.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn focus_navigation_reports_only_the_visible_landmark_under_zoom(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    add_an_item_to_active_pane(cx, &workspace, 1);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        panel
    });
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    for zoomed in [false, true, false] {
        panel.update(cx, |_, cx| {
            cx.emit(if zoomed {
                PanelEvent::ZoomIn
            } else {
                PanelEvent::ZoomOut
            })
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(window.is_a11y_active());
            let regions = &workspace.region_focus_handles;
            assert!(regions.right_dock.contains(&panel.focus_handle(cx), window));
            assert_eq!(regions.editor.is_rendered(window), !zoomed);
            let tree = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
            let nodes = tree["nodes"].as_object().expect("tree nodes");
            let count = |label: &str, role: &str| {
                nodes
                    .values()
                    .filter(|node| node["aria"]["label"] == label && node["aria"]["role"] == role)
                    .count()
            };
            assert_eq!(count(ui::t("Right dock"), "Complementary"), 1);
            assert_eq!(count(ui::t("Editor"), "Main"), usize::from(!zoomed));
        });
    }
}

#[gpui::test]
async fn deferred_dock_focus_cannot_escape_a_background_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let other = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let source = add_an_item_to_active_pane(cx, &workspace, 1);
    workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel, window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
    });
    cx.focus(&source);
    cx.run_until_parked();
    let current = cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.activate_pane_in_direction(SplitDirection::Right, window, cx);
        });
        multi.update(cx, |multi, cx| multi.test_add_workspace(other, window, cx))
    });
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(!workspace.owns_window_chrome());
        workspace.move_part_focus(true, window, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(current.focus_handle(cx).contains_focused(window, cx));
        assert_eq!(multi.read(cx).workspace(), &current);
    });
}

#[gpui::test]
async fn focus_navigation_rejects_a_detached_child_held_by_a_modal(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let (item, child) = workspace.update_in(cx, |workspace, window, cx| {
        let item = cx.new(|cx| TestItem::new(cx).with_child_focus_handles(1, cx));
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        let child = item
            .read(cx)
            .child_focus_handles
            .first()
            .expect("one child")
            .clone();
        (item, child)
    });
    cx.run_until_parked();
    cx.update(|window, cx| child.focus(window, cx));
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, TestModal::new)
    });
    cx.run_until_parked();
    item.update(cx, |item, cx| {
        item.child_focus_handles.clear();
        cx.notify();
    });
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(!child.is_rendered(window));
        assert!(workspace.hide_modal(window, cx));
    });
    cx.run_until_parked();
    cx.update(|window, cx| assert!(item.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn focus_navigation_does_not_leave_a_maximized_editor(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    add_an_item_to_active_pane(cx, &workspace, 1);
    let second = split_pane(cx, &workspace);
    cx.focus(&second);
    cx.run_until_parked();
    let item = add_an_item_to_active_pane(cx, &workspace, 2);
    cx.focus(&item);
    cx.run_until_parked();
    cx.dispatch_action(ToggleEditorZoom);
    cx.run_until_parked();
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.is_pane_maximized());
        assert_eq!(workspace.active_pane(), &second);
        assert!(item.focus_handle(cx).is_focused(window));
    });
    second.update_in(cx, |pane, window, cx| pane.zoom_in(&ZoomIn, window, cx));
    cx.run_until_parked();
    cx.dispatch_action(ActivatePaneLeft);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(second.read(cx).is_zoomed());
        assert_eq!(workspace.active_pane(), &second);
        assert!(item.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn focus_navigation_changes_the_active_split_before_the_next_frame(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let first = add_an_item_to_active_pane(cx, &workspace, 1);
    let second = split_pane(cx, &workspace);
    cx.focus(&first);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert_ne!(workspace.active_pane(), &second);
        workspace.activate_pane_in_direction(SplitDirection::Right, window, cx);
        assert!(second.focus_handle(cx).is_focused(window));
        assert_eq!(workspace.active_pane(), &second);
    });
}

#[gpui::test]
async fn focus_navigation_background_split_never_takes_keyboard_ownership(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    cx.focus(&editor);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(editor.focus_handle(cx).is_focused(window));
        workspace.split_pane_without_focus(
            workspace.active_pane().clone(),
            SplitDirection::Right,
            window,
            cx,
        );
        assert!(editor.focus_handle(cx).is_focused(window));
    });
    cx.run_until_parked();
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
async fn modal_focus_follows_a_retained_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let other = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    cx.focus(&editor);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, TestModal::new)
    });
    cx.run_until_parked();
    let modal = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_modal::<TestModal>(cx)
            .expect("first modal")
    });
    cx.update(|window, cx| assert!(modal.focus_handle(cx).is_focused(window)));
    multi.update_in(cx, |multi, window, cx| {
        multi.retain_active_workspace(cx);
        multi.test_add_workspace(other, window, cx);
    });
    cx.run_until_parked();
    multi.update_in(cx, |multi, window, cx| {
        multi.activate(workspace.clone(), None, window, cx)
    });
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert_eq!(workspace.active_modal::<TestModal>(cx), Some(modal.clone()));
        assert!(modal.focus_handle(cx).is_focused(window));
        assert!(workspace.hide_modal(window, cx));
        // Search and command palette capture their context in the same update.
        assert!(editor.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn modal_focus_is_available_to_the_next_picker_in_the_same_update(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    cx.focus(&editor);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, TestModal::new)
    });
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.hide_modal(window, cx));
        assert!(editor.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn modal_focus_preserves_a_later_user_choice(cx: &mut TestAppContext) {
    let (workspace, cx) = focus_workspace(cx).await;
    let editor = add_an_item_to_active_pane(cx, &workspace, 1);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        panel
    });
    cx.run_until_parked();
    for before in [true, false] {
        cx.focus(&editor);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, TestModal::new)
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            if before {
                panel.focus_handle(cx).focus(window, cx);
            }
            assert!(workspace.hide_modal(window, cx));
            if !before {
                panel.focus_handle(cx).focus(window, cx);
            }
        });
        cx.run_until_parked();
        cx.update(|window, cx| assert!(panel.focus_handle(cx).is_focused(window)));
    }
}
