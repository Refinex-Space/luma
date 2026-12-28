use super::*;
use gpui::{TestAppContext, VisualTestContext};
use project::{FakeFs, Project};
use serde_json::json;
use settings::SettingsStore;
use util::path;
use workspace::MultiWorkspace;

async fn setup(
    cx: &mut TestAppContext,
) -> (VisualTestContext, Entity<Workspace>, Entity<FindPanel>) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
    });
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(path!("/sample"), json!({"a.txt":"🙂 词 词", "b.txt":"词"}))
        .await;
    let project = Project::test(fs, [path!("/sample").as_ref()], cx).await;
    let mut files = Vec::new();
    for path in [path!("/sample/a.txt"), path!("/sample/b.txt")] {
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(path, cx))
            .await
            .expect("file");
        let ranges = buffer.read_with(cx, |buffer, _| {
            buffer
                .text()
                .match_indices('词')
                .map(|(start, matched)| buffer.anchor_range_inside(start..start + matched.len()))
                .collect()
        });
        files.push((buffer, ranges));
    }
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
        show_results(
            workspace,
            OpenFindInFiles {
                query: "词".to_owned(),
                ..Default::default()
            },
            files,
            window,
            cx,
        );
        workspace.panel::<FindPanel>(cx).expect("registered panel")
    });
    cx.run_until_parked();
    (cx, workspace, panel)
}

fn add_results(cx: &mut VisualTestContext, workspace: &Entity<Workspace>, query: &str) {
    let buffer = cx.new(|cx| Buffer::local(query.to_owned(), cx));
    let anchors = buffer.read_with(cx, |buffer, _| buffer.anchor_range_inside(0..query.len()));
    workspace.update_in(cx, |workspace, window, cx| {
        show_results(
            workspace,
            OpenFindInFiles {
                query: query.to_owned(),
                ..Default::default()
            },
            vec![(buffer, vec![anchors])],
            window,
            cx,
        );
    });
    cx.run_until_parked();
}

fn draw_menu_frames(cx: &mut VisualTestContext) {
    // PopoverMenu waits for its deferred view to be in the focus tree.
    for _ in 0..3 {
        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        });
    }
}

#[gpui::test]
async fn long_titles_keep_the_selected_tab_and_overflow_reachable(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    for suffix in ["甲", "乙", "丙"] {
        add_results(
            &mut cx,
            &workspace,
            &format!("{}\n{suffix}", "跨文件查找".repeat(10)),
        );
    }
    cx.simulate_resize(gpui::size(px(300.), px(600.)));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let active = cx.debug_bounds("find-panel-tab-2").expect("current tab");
    assert!(
        active.size.width >= px(64.),
        "query must be readable: {active:?}"
    );
    let overflow = cx.debug_bounds("ICON-ChevronDown").expect("show all tabs");
    let hide = cx.debug_bounds("ICON-Dash").expect("hide Find");
    assert!(active.right() <= overflow.left() && overflow.right() <= hide.left());
    assert!(hide.right() <= px(300.));
    cx.update(|window, _| {
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
        let nodes = tree["nodes"].as_object().expect("nodes");
        for (role, label) in [
            ("Toolbar", ui::t("Find")),
            ("TabList", ui::t("Search Results")),
            ("Button", ui::t("Show All Tabs")),
            ("Button", ui::t("Hide Tool Window")),
        ] {
            assert!(
                nodes
                    .values()
                    .any(|node| { node["aria"]["role"] == role && node["aria"]["label"] == label }),
                "{role} {label}"
            );
        }
        let title = format!("{} 丙", "跨文件查找".repeat(10));
        assert!(nodes.values().any(|node| {
            node["aria"]["role"] == "Tab"
                && node["aria"]["label"]
                    .as_str()
                    .is_some_and(|label| label.starts_with(&title))
        }));
    });
    cx.simulate_click(overflow.center(), gpui::Modifiers::default());
    draw_menu_frames(&mut cx);
    panel.update_in(&mut cx, |panel, window, cx| {
        assert!(
            panel.results_menu.is_deployed(),
            "overflow at {overflow:?} didn't open"
        );
        assert!(
            panel.results_menu.is_focused(window, cx),
            "popup didn't take focus"
        );
    });
    cx.update(|window, cx| {
        // The dock caches the panel. An idle draw replays its prepaint commands,
        // while the debug tree only records nodes created in the current frame.
        window.refresh();
        window.draw(cx).clear(cx);
        let tree = window
            .debug_a11y_tree_json()
            .expect("menu accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid menu tree");
        let nodes = tree["nodes"].as_object().expect("menu nodes");
        for (index, suffix) in ["甲", "乙", "丙"].iter().enumerate() {
            let title = format!("{}. {} {suffix}", index + 1, "跨文件查找".repeat(10));
            let close = format!("{} · {title}", ui::t("Close Tab"));
            for (label, role) in [(title, "MenuItem"), (close, "Button")] {
                assert!(
                    nodes.values().any(|node| {
                        node["aria"]["role"] == role && node["aria"]["label"] == label
                    }),
                    "missing full {role} label at {index}, menu nodes {:?}",
                    nodes
                        .values()
                        .filter_map(|node| {
                            let role = node["aria"]["role"].as_str()?;
                            let label = node["aria"]["label"].as_str().unwrap_or_default();
                            (role.starts_with("Menu") || label.contains("跨文件查找"))
                                .then_some((role, label))
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
    });
    cx.dispatch_action(menu::SelectFirst);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    panel.update_in(&mut cx, |panel, window, _| {
        assert_eq!(panel.active, 0);
        assert!(panel.focus.is_focused(window));
    });
    cx.simulate_resize(gpui::size(px(1050.), px(600.)));
    cx.run_until_parked();
    for selector in ["find-panel-tab-0", "find-panel-tab-1", "find-panel-tab-2"] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
}

#[gpui::test]
async fn compact_menu_preserves_the_panel_when_clearing_and_results_when_hiding(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    add_results(&mut cx, &workspace, "另一次查找");
    cx.simulate_resize(gpui::size(px(210.), px(600.)));
    cx.run_until_parked();
    let open_menu = |cx: &mut VisualTestContext| {
        let trigger = cx.debug_bounds("ICON-ChevronDown").expect("tabs");
        cx.simulate_click(trigger.center(), gpui::Modifiers::default());
        draw_menu_frames(cx);
    };
    open_menu(&mut cx);
    let first = cx.debug_bounds("MENU_ITEM-1. 词").expect("first search");
    cx.simulate_click(first.center(), gpui::Modifiers::default());
    panel.read_with(&cx, |panel, _| assert_eq!(panel.active, 0));
    open_menu(&mut cx);
    cx.dispatch_action(menu::SelectLast);
    cx.dispatch_action(menu::Confirm);
    panel.update_in(&mut cx, |panel, window, cx| {
        assert_eq!(panel.tabs.len(), 1);
        assert_eq!(
            panel.tabs.first().expect("remaining search").query.query,
            "另一次查找"
        );
        assert!(panel.focus.is_focused(window));
        assert!(workspace.read(cx).bottom_dock().read(cx).is_open());
    });
    let hide = cx.debug_bounds("ICON-Dash").expect("hide Find");
    cx.simulate_click(hide.center(), gpui::Modifiers::default());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(!workspace.bottom_dock().read(cx).is_open());
        assert!(
            workspace
                .active_pane()
                .focus_handle(cx)
                .contains_focused(window, cx)
        );
        workspace.focus_panel::<FindPanel>(window, cx);
    });
    cx.run_until_parked();
    panel.read_with(&cx, |panel, _| assert_eq!(panel.tabs.len(), 1));
    open_menu(&mut cx);
    let close = cx.debug_bounds("ICON-Close").expect("close result tab");
    cx.simulate_click(close.center(), gpui::Modifiers::default());
    panel.update_in(&mut cx, |panel, window, cx| {
        assert!(panel.tabs.is_empty());
        assert!(panel.focus.is_focused(window));
        assert!(workspace.read(cx).bottom_dock().read(cx).is_open());
    });
}

#[gpui::test]
async fn replacing_results_while_a_menu_is_pressed_invalidates_the_popup(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    for _ in 0..2 {
        add_results(&mut cx, &workspace, "相同的中文搜索条件");
    }
    cx.simulate_resize(gpui::size(px(280.), px(600.)));
    cx.run_until_parked();
    let trigger = cx.debug_bounds("ICON-ChevronDown").expect("tabs");
    cx.simulate_click(trigger.center(), gpui::Modifiers::default());
    draw_menu_frames(&mut cx);
    let first = cx.debug_bounds("MENU_ITEM-1. 词").expect("first search");
    cx.simulate_mouse_down(
        first.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    add_results(&mut cx, &workspace, "相同的中文搜索条件");
    cx.simulate_mouse_up(
        first.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    draw_menu_frames(&mut cx);
    panel.update_in(&mut cx, |panel, window, _| {
        assert!(!panel.results_menu.is_deployed());
        assert_eq!(panel.tabs.len(), MAX_TABS);
        assert_eq!(panel.active, MAX_TABS - 1);
        assert!(panel.focus.is_focused(window));
    });
}

#[gpui::test]
async fn tab_and_enter_reach_results_menu_and_close_only_the_chosen_tab(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let enter = cx.update(|_, cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )
        .expect("default keys");
        cx.bind_keys(bindings);
        gpui::Keystroke::parse_with_os("enter", cx.platform_info().os).expect("Enter")
    });
    add_results(&mut cx, &workspace, "相同的中文搜索条件");
    add_results(&mut cx, &workspace, "相同的中文搜索条件");
    cx.simulate_resize(gpui::size(px(290.), px(600.)));
    cx.run_until_parked();
    let original = panel.read_with(&cx, |panel, _| {
        panel
            .tabs
            .last()
            .expect("last search")
            .files
            .first()
            .expect("result")
            .buffer
            .clone()
    });
    cx.simulate_keystrokes("tab");
    panel.update_in(&mut cx, |panel, window, cx| {
        assert!(!panel.focus.is_focused(window), "Tab stayed on results");
        assert!(panel.focus.contains_focused(window, cx), "Tab left panel");
    });
    cx.simulate_keystrokes("tab enter");
    cx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
    draw_menu_frames(&mut cx);
    panel.update_in(&mut cx, |panel, window, cx| {
        assert!(panel.results_menu.is_deployed(), "keyboard didn't open");
        assert!(panel.results_menu.is_focused(window, cx));
    });
    cx.simulate_keystrokes("home tab ctrl-enter");
    panel.update_in(&mut cx, |panel, window, _| {
        assert_eq!(panel.tabs.len(), 2);
        assert_eq!(panel.active, 1);
        let active = panel
            .tabs
            .get(panel.active)
            .expect("unchanged current search");
        assert_eq!(active.files.first().expect("result").buffer, original);
        assert!(panel.focus.is_focused(window));
    });
    cx.simulate_keystrokes("enter");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("opened result");
        assert!(editor.focus_handle(cx).is_focused(window));
    });
    cx.simulate_keystrokes("tab");
    panel.update_in(&mut cx, |panel, window, cx| {
        assert!(!panel.focus.contains_focused(window, cx));
    });
}

#[gpui::test]
async fn releasing_a_clear_press_after_the_oldest_tab_is_evicted_keeps_new_results(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    add_results(&mut cx, &workspace, "相同");
    add_results(&mut cx, &workspace, "相同");
    let clear = cx
        .debug_bounds("ICON-Eraser")
        .expect("clear active search")
        .center();
    cx.simulate_mouse_down(clear, gpui::MouseButton::Left, gpui::Modifiers::default());
    add_results(&mut cx, &workspace, "相同");
    cx.simulate_mouse_up(clear, gpui::MouseButton::Left, gpui::Modifiers::default());
    panel.read_with(&cx, |panel, _| {
        assert_eq!(panel.tabs.len(), MAX_TABS);
        assert_eq!(panel.active, MAX_TABS - 1);
    });
}

#[gpui::test]
async fn releasing_a_press_after_new_results_does_not_open_the_replacement(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, _) = setup(cx).await;
    let hit = cx
        .debug_bounds("find-panel-row-1")
        .expect("first hit")
        .center();
    cx.simulate_mouse_down(hit, gpui::MouseButton::Left, gpui::Modifiers::default());
    add_results(&mut cx, &workspace, "新结果");
    cx.simulate_mouse_up(hit, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert!(workspace.active_item_as::<Editor>(cx).is_none());
    });
}

#[gpui::test]
async fn fold_navigate_reopen_and_jump_after_edits(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let buffer = panel.read_with(&cx, |panel, _| {
        let tab = panel.tabs.first().expect("results");
        assert_eq!((tab.count, tab.rows.len(), tab.selected), (3, 5, 1));
        tab.files.first().expect("first file").buffer.clone()
    });
    cx.dispatch_action(menu::SelectParent);
    cx.dispatch_action(menu::SelectParent);
    panel.read_with(&cx, |panel, _| {
        let tab = panel.tabs.first().expect("results");
        assert_eq!((tab.rows.len(), tab.selected), (3, 0));
    });
    cx.dispatch_action(menu::SelectChild);
    cx.dispatch_action(menu::SelectChild);
    cx.dispatch_action(menu::SelectNext);
    buffer.update(&mut cx, |buffer, cx| {
        buffer.edit([(0..0, "line\n")], None, cx);
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert!(!workspace.bottom_dock().read(cx).is_open())
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_panel::<FindPanel>(window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("selected editor");
    editor.update(&mut cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest::<MultiBufferOffset>(&snapshot);
        assert_eq!(
            selection.start.0..selection.end.0,
            "line\n🙂 词 ".len().."line\n🙂 词 词".len()
        );
        assert_eq!(editor.text(cx), "line\n🙂 词 词");
    });
}

#[gpui::test]
async fn click_opens_match_and_secondary_confirm_splits_right(cx: &mut TestAppContext) {
    let (mut cx, workspace, _panel) = setup(cx).await;
    let row = cx
        .debug_bounds("find-panel-row-4")
        .expect("second file match")
        .center();
    cx.simulate_click(row, gpui::Modifiers::default());
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let editor = workspace.active_item_as::<Editor>(cx).expect("second file");
        assert_eq!(editor.read(cx).text(cx), "词");
        workspace.focus_panel::<FindPanel>(window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::SelectPrevious);
    cx.dispatch_action(menu::SelectPrevious);
    cx.dispatch_action(menu::SecondaryConfirm);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 2);
        let editor = workspace.active_item_as::<Editor>(cx).expect("first file");
        assert_eq!(editor.read(cx).text(cx), "🙂 词 词");
    });
}

#[gpui::test]
async fn tabs_release_old_buffers_and_preserve_search_options(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let mut oldest = None;
    for index in 0..=MAX_TABS {
        let buffer = cx.new(|cx| Buffer::local("word", cx));
        if index == 0 {
            oldest = Some(buffer.downgrade());
        }
        let anchors = buffer.read_with(&cx, |buffer, _| buffer.anchor_range_inside(0..4));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            show_results(
                workspace,
                OpenFindInFiles {
                    query: format!("word{index}"),
                    case_sensitive: true,
                    mask: Some("*.txt".into()),
                    ..Default::default()
                },
                vec![(buffer, vec![anchors])],
                window,
                cx,
            );
        });
    }
    cx.run_until_parked();
    assert!(oldest.expect("first buffer").upgrade().is_none());
    panel.read_with(&cx, |panel, _| {
        assert_eq!(panel.tabs.len(), MAX_TABS);
        let query = &panel.tabs.get(panel.active).expect("active tab").query;
        assert_eq!(query.query, format!("word{MAX_TABS}"));
        assert_eq!(query.mask.as_deref(), Some("*.txt"));
        assert!(query.case_sensitive);
    });
}

#[gpui::test]
fn snippets_clip_at_utf8_boundaries_and_handle_empty_matches(cx: &mut TestAppContext) {
    let prefix = format!("{}\t", "甲".repeat(24));
    let text = format!("{prefix}🙂{}\nnext", "乙".repeat(100));
    let buffer = cx.new(|cx| Buffer::local(text, cx));
    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.as_text_snapshot();
        let start = prefix.len();
        let (line, highlight) = snippet(snapshot, start..start + "🙂".len());
        assert_eq!(line.get(highlight), Some("🙂"));
        assert!(!line.contains('\t'));
        let (line, highlight) = snippet(snapshot, start..start);
        assert_eq!(line.get(highlight), Some("│"));
        let (line, _) = snippet(snapshot, start..snapshot.len());
        assert!(!line.contains("next"));
    });
}

#[gpui::test]
async fn closing_find_returns_input_to_the_active_editor(cx: &mut TestAppContext) {
    let (mut cx, workspace, _panel) = setup(cx).await;
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("active editor");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_panel::<FindPanel>(window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}
