use super::*;
use editor::MultiBufferOffset;
use gpui::{TestAppContext, VisualTestContext};
use project::navigation::{NavigationQuery, NavigationResults};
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

fn navigation_results(
    workspace: &Entity<Workspace>,
    panel: &Entity<FindPanel>,
    cx: &VisualTestContext,
) -> NavigationResults {
    panel.read_with(cx, |panel, cx| {
        let files = &panel.tabs.first().expect("text results").files;
        let source = &files.first().expect("origin").buffer;
        let mut locations = files.iter().flat_map(|file| {
            file.ranges.iter().map(|range| project::Location {
                buffer: file.buffer.clone(),
                range: range.clone(),
            })
        });
        let first = locations.next().expect("first location");
        let second = locations.next().expect("second location");
        let third = locations.next().expect("third location");
        let invalid = project::Location {
            buffer: first.buffer.clone(),
            range: first.range.end..first.range.start,
        };
        NavigationQuery::capture(workspace.read(cx).project(), source, cx)
            .expect("local source")
            .resolve([first.clone(), third, second, first, invalid], cx)
            .expect("current query")
    })
}

fn pin(workspace: &Entity<Workspace>, results: NavigationResults, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        editor::semantic_results::pin(workspace, "引用 · 词".into(), results, window, cx);
    });
    cx.run_until_parked();
}

fn accessible_labels(role: &str, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        let data = window.debug_a11y_tree_json().expect("active accessibility");
        let tree: serde_json::Value = serde_json::from_str(&data).expect("valid tree");
        tree["nodes"]
            .as_object()
            .expect("nodes")
            .values()
            .filter(|node| node["aria"]["role"] == role)
            .filter_map(|node| node["aria"]["label"].as_str().map(str::to_owned))
            .collect()
    })
}

fn click_row(panel: &Entity<FindPanel>, index: usize, cx: &mut VisualTestContext) {
    let point = panel.read_with(cx, |panel, _| {
        let tab = panel.tabs.get(panel.active).expect("results");
        let scroll = tab.scroll.0.borrow();
        let bounds = scroll.base_handle.bounds();
        let height = scroll.last_item_size.expect("layout").contents.height / tab.rows.len() as f32;
        let point = gpui::point(
            bounds.center().x,
            bounds.top() + scroll.base_handle.offset().y + height * (index as f32 + 0.5),
        );
        assert!(bounds.contains(&point), "row {index} in {bounds:?}");
        point
    });
    cx.simulate_click(point, gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
async fn pinned_locations_are_grouped_and_previewed_before_confirmation(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    cx.simulate_accessibility_activation();
    let results = navigation_results(&workspace, &panel, &cx);
    assert_eq!(results.omitted(), 1);
    pin(&workspace, results, &mut cx);
    panel.update_in(&mut cx, |panel, window, cx| {
        assert_eq!(panel.tabs.len(), 2, "pin must open a new Find tab");
        let tab = panel.tabs.get(panel.active).expect("pinned results");
        assert_eq!((tab.files.len(), tab.count, tab.rows.len()), (2, 3, 5));
        assert!(tab.title().contains("引用 · 词"));
        assert!(panel.focus.is_focused(window));
        assert!(workspace.read(cx).active_item_as::<Editor>(cx).is_none());
        assert!(
            !tab.actions()
                .iter()
                .any(|(_, _, action)| matches!(action, ResultAction::Edit))
        );
    });
    assert!(
        accessible_labels("Region", &mut cx)
            .iter()
            .any(|label| label == ui::t("Preview"))
    );
    assert!(
        accessible_labels("Status", &mut cx)
            .contains(&ui::t("{count} unverified locations omitted").replace("{count}", "1"))
    );
    let actions = accessible_labels("Button", &mut cx);
    assert!(
        actions
            .iter()
            .any(|label| label == ui::t("Open in Right Split"))
    );
    assert!(!actions.iter().any(|label| label == ui::t("Edit Search")));
    click_row(&panel, 2, &mut cx);
    panel.update_in(&mut cx, |panel, window, cx| {
        let tab = panel.tabs.get(panel.active).expect("pin");
        assert_eq!(tab.selected, 2);
        panel.result_action(tab.id, ResultAction::Edit, window, cx);
    });
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(!workspace.has_active_modal(window, cx));
    });
    workspace.read_with(&cx, |workspace, cx| {
        assert!(workspace.active_item_as::<Editor>(cx).is_none());
        assert!(!workspace.active_pane().read(cx).can_navigate_backward());
    });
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
            "🙂 词 ".len().."🙂 词 词".len()
        );
    });
}

#[gpui::test]
async fn a_revoked_pin_cannot_open_even_if_its_anchors_still_resolve(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};

    let (mut cx, workspace, panel) = setup(cx).await;
    let permitted = Rc::new(Cell::new(true));
    let results = navigation_results(&workspace, &panel, &cx).with_guard({
        let permitted = permitted.clone();
        move |_| permitted.get()
    });
    pin(&workspace, results, &mut cx);
    panel.update_in(&mut cx, |panel, window, cx| {
        assert_eq!(panel.tabs.len(), 2);
        panel.confirm(true, window, cx);
        permitted.set(false);
    });
    cx.run_until_parked();
    permitted.set(true);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    panel.read_with(&cx, |panel, cx| {
        let tab = panel.tabs.get(panel.active).expect("expired tab");
        assert!(tab.files.is_empty() && tab.rows.is_empty());
        assert_eq!(tab.count, 0);
        assert!(!tab.title().contains('词'));
        assert_eq!(Rc::strong_count(&permitted), 1, "release guards");
        assert_eq!(workspace.read(cx).panes().len(), 1);
        assert!(workspace.read(cx).active_item_as::<Editor>(cx).is_none());
    });
}

#[gpui::test]
async fn editing_a_source_invalidates_an_inactive_pin_without_changing_the_text_search(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let results = navigation_results(&workspace, &panel, &cx);
    let target_only = panel.read_with(&cx, |panel, cx| {
        let location = results
            .checked(cx)
            .expect("valid results")
            .get(1)
            .expect("other file");
        let source = &panel
            .tabs
            .first()
            .expect("text search")
            .files
            .first()
            .expect("origin")
            .buffer;
        assert_ne!(source, &location.buffer);
        results
            .select([location.clone()], cx)
            .expect("only the target")
    });
    pin(&workspace, target_only, &mut cx);
    let source = panel.update_in(&mut cx, |panel, window, cx| {
        assert_eq!(panel.tabs.len(), 2);
        let id = panel.tabs.first().expect("text search").id;
        panel.result_action(id, ResultAction::Select, window, cx);
        panel
            .tabs
            .first()
            .expect("text search")
            .files
            .first()
            .expect("origin")
            .buffer
            .clone()
    });
    cx.dispatch_action(menu::Cancel);
    source.update(&mut cx, |source, cx| {
        source.edit([(0..0, "updated ")], None, cx);
    });
    cx.run_until_parked();
    panel.read_with(&cx, |panel, cx| {
        assert!(!workspace.read(cx).bottom_dock().read(cx).is_open());
        assert_eq!(panel.active, 0);
        let text = panel.tabs.first().expect("text search");
        assert_eq!(text.count, 3);
        assert_eq!(text.title(), "词");
        let expired = panel.tabs.last().expect("expired pin");
        assert!(expired.files.is_empty() && expired.rows.is_empty());
        assert!(!expired.title().contains('词'));
    });
}

#[gpui::test]
async fn same_named_roots_keep_distinct_groups_tabs_and_selection(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    cx.simulate_accessibility_activation();
    let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
    let fs = project.read_with(&cx, |project, _| project.fs().as_fake());
    fs.insert_tree(path!("/other/sample"), json!({"a.txt":"词 second"}))
        .await;
    let tree = project
        .update(&mut cx, |project, cx| {
            project.create_worktree(path!("/other/sample"), true, cx)
        })
        .await
        .expect("second root");
    tree.read_with(&cx, |tree, _| {
        tree.as_local().expect("local").scan_complete()
    })
    .await;
    let other = project
        .update(&mut cx, |project, cx| {
            project.open_local_buffer(path!("/other/sample/a.txt"), cx)
        })
        .await
        .expect("other file");
    cx.run_until_parked();
    let first = navigation_results(&workspace, &panel, &cx);
    let second = other.read_with(&cx, |buffer, cx| {
        let other_hit = project::Location {
            buffer: other.clone(),
            range: buffer.anchor_range_inside(0.."词".len()),
        };
        let original = first
            .checked(cx)
            .expect("original")
            .first()
            .expect("hit")
            .clone();
        NavigationQuery::capture(&project, &other, cx)
            .expect("source")
            .resolve([other_hit, original], cx)
            .expect("both roots")
    });
    pin(&workspace, first, &mut cx);
    cx.dispatch_action(menu::SelectNext);
    pin(&workspace, second, &mut cx);
    let files = accessible_labels("TreeItem", &mut cx);
    for path in [path!("sample/a.txt"), path!("other/sample/a.txt")] {
        assert!(
            files.iter().any(|label| label == path),
            "{path} in {files:?}"
        );
    }
    panel.update_in(&mut cx, |panel, window, cx| {
        let first = panel.tabs.get(1).expect("first pin");
        let second = panel.tabs.get(2).expect("second pin");
        assert!(first.title().contains("sample"));
        assert!(second.title().contains(path!("other/sample")));
        assert_eq!((first.selected, second.selected), (2, 1));
        assert_eq!(second.files.len(), 2);
        assert_eq!(second.files.first().expect("other").buffer, other);
        panel.result_action(first.id, ResultAction::Select, window, cx);
    });
    cx.dispatch_action(menu::SelectParent);
    cx.dispatch_action(menu::SelectParent);
    panel.update_in(&mut cx, |panel, window, cx| {
        let first = panel.tabs.get(1).expect("first pin");
        let second = panel.tabs.get(2).expect("second pin");
        assert_eq!((first.rows.len(), second.rows.len()), (3, 4));
        panel.result_action(second.id, ResultAction::Select, window, cx);
    });
    cx.dispatch_action(menu::SecondaryConfirm);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 2);
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("selected other root");
        assert_eq!(editor.read(cx).text(cx), "词 second");
    });
}

#[gpui::test]
async fn limits_never_evict_a_pin_and_close_releases_its_preview(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let results = navigation_results(&workspace, &panel, &cx);
    for _ in 0..MAX_TABS {
        pin(&workspace, results.clone(), &mut cx);
    }
    let ids = |cx: &VisualTestContext| {
        panel.read_with(cx, |panel, _| {
            panel.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>()
        })
    };
    let pinned = ids(&cx);
    assert_eq!(pinned.len(), MAX_TABS);
    let preview = panel.read_with(&cx, |panel, _| {
        let first = panel.tabs.first().expect("oldest pin");
        let ResultSource::Pinned(pin) = &first.source else {
            panic!("missing first pin")
        };
        assert_ne!(
            first.title(),
            panel.tabs.last().expect("latest pin").title()
        );
        Arc::downgrade(&pin.preview)
    });
    pin(&workspace, results, &mut cx);
    assert_eq!(ids(&cx), pinned);
    let notice = NotificationId::unique::<FindResultsLimit>();
    workspace.update(&mut cx, |workspace, cx| {
        assert!(workspace.has_notification(&notice));
        workspace.dismiss_toast(&notice, cx);
    });
    add_results(&mut cx, &workspace, "new text");
    assert_eq!(ids(&cx), pinned);
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.has_notification(&notice))
    });
    panel.update_in(&mut cx, |panel, window, cx| {
        let id = panel.tabs.first().expect("oldest pin").id;
        panel.result_action(id, ResultAction::Close, window, cx);
    });
    cx.run_until_parked();
    assert!(preview.upgrade().is_none());
    add_results(&mut cx, &workspace, "new text");
    panel.read_with(&cx, |panel, _| {
        assert_eq!(panel.tabs.len(), MAX_TABS);
        assert_eq!(panel.tabs.last().expect("text").title(), "new text");
    });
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
        let ResultSource::Text(query) = &panel.tabs.first().expect("remaining search").source
        else {
            panic!("expected an editable search");
        };
        assert_eq!(query.query, "另一次查找");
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

fn bind_keys(cx: &mut VisualTestContext) -> gpui::Keystroke {
    cx.update(|_, cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )
        .expect("default keys");
        cx.bind_keys(bindings);
        gpui::Keystroke::parse_with_os("enter", cx.platform_info().os).expect("Enter")
    })
}

#[gpui::test]
async fn compact_pins_keep_their_preview_and_keyboard_split_action(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let enter = bind_keys(&mut cx);
    let results = navigation_results(&workspace, &panel, &cx);
    cx.simulate_resize(gpui::size(px(230.), px(760.)));
    cx.simulate_accessibility_activation();
    pin(&workspace, results, &mut cx);
    click_row(&panel, 1, &mut cx);
    assert!(
        accessible_labels("Region", &mut cx)
            .iter()
            .any(|label| label == ui::t("Preview"))
    );
    assert!(
        accessible_labels("Tab", &mut cx)
            .iter()
            .any(|label| label.contains("引用 · 词"))
    );
    cx.simulate_keystrokes("tab tab enter");
    cx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
    draw_menu_frames(&mut cx);
    let actions = accessible_labels("MenuItem", &mut cx);
    for expected in [
        ui::t("Close Tab"),
        ui::t("Open File"),
        ui::t("Open in Right Split"),
    ] {
        assert!(
            actions.iter().any(|label| label == expected),
            "{expected} in {actions:?}"
        );
    }
    assert!(!actions.iter().any(|label| label == ui::t("Edit Search")));
    cx.simulate_keystrokes("end up up enter");
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(workspace.panes().len(), 2);
        let editor = workspace.active_item_as::<Editor>(cx).expect("split");
        assert!(editor.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn restoring_trust_closes_a_stale_menu_and_cannot_revive_the_pin(cx: &mut TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust};

    let (mut cx, workspace, panel) = setup(cx).await;
    let (store, tree, trusted) = cx.update(|_, cx| {
        trusted_worktrees::init(Default::default(), cx);
        let project = workspace.read(cx).project().read(cx);
        let store = project.worktree_store();
        let tree = project
            .visible_worktrees(cx)
            .next()
            .expect("tree")
            .read(cx)
            .id();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let trusted = TrustedWorktrees::try_get_global(cx).expect("test trust store");
        trusted.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        (store, tree, trusted)
    });
    let enter = bind_keys(&mut cx);
    cx.simulate_resize(gpui::size(px(230.), px(760.)));
    cx.simulate_accessibility_activation();
    let results = navigation_results(&workspace, &panel, &cx);
    pin(&workspace, results.clone(), &mut cx);
    cx.simulate_keystrokes("tab tab enter");
    cx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
    draw_menu_frames(&mut cx);
    panel.read_with(&cx, |panel, _| assert!(panel.results_menu.is_deployed()));
    trusted.update(&mut cx, |trusted, cx| {
        trusted.clear_trusted_paths(cx);
        trusted.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    draw_menu_frames(&mut cx);
    pin(&workspace, results, &mut cx);
    panel.read_with(&cx, |panel, _| {
        assert!(!panel.results_menu.is_deployed());
        assert_eq!(panel.tabs.len(), 2);
        let tab = panel.tabs.get(panel.active).expect("expired tab");
        assert!(matches!(tab.source, ResultSource::Expired));
    });
    assert!(
        !accessible_labels("Tab", &mut cx)
            .iter()
            .any(|label| label.contains("引用 · 词"))
    );
    assert!(
        !accessible_labels("Region", &mut cx)
            .iter()
            .any(|label| label == ui::t("Preview"))
    );
    assert!(
        accessible_labels("Status", &mut cx)
            .iter()
            .any(|label| label == ui::t("Results changed. Run the query again."))
    );
    cx.dispatch_action(menu::SecondaryConfirm);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 1);
        assert!(workspace.active_item_as::<Editor>(cx).is_none());
    });
}

#[gpui::test]
async fn tab_and_enter_reach_results_menu_and_close_only_the_chosen_tab(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let enter = bind_keys(&mut cx);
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
async fn closing_results_cancels_a_deferred_split(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    panel.update_in(&mut cx, |panel, window, cx| {
        let id = panel.tabs.get(panel.active).expect("active results").id;
        panel.confirm(true, window, cx);
        panel.result_action(id, ResultAction::Close, window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 1);
        assert!(workspace.active_item_as::<Editor>(cx).is_none());
    });
}

#[gpui::test]
async fn back_after_a_second_hit_on_the_same_line_returns_to_the_first_hit(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, _) = setup(cx).await;
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_panel::<FindPanel>(window, cx);
    });
    cx.dispatch_action(menu::SelectNext);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let cursor = |cx: &mut VisualTestContext| {
        let editor = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            .expect("opened file");
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor
                .selections
                .newest::<MultiBufferOffset>(&snapshot)
                .head()
                .0
        })
    };
    assert_eq!(cursor(&mut cx), "🙂 词 词".len());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.go_back(workspace.active_pane().downgrade(), window, cx)
        })
        .await
        .expect("go back");
    cx.run_until_parked();
    assert_eq!(cursor(&mut cx), "🙂 词".len());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.go_forward(workspace.active_pane().downgrade(), window, cx)
        })
        .await
        .expect("go forward");
    cx.run_until_parked();
    assert_eq!(cursor(&mut cx), "🙂 词 词".len());
}

#[gpui::test]
async fn split_results_can_navigate_back_after_the_origin_editor_closes(cx: &mut TestAppContext) {
    let (mut cx, workspace, _) = setup(cx).await;
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let origin = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_panel::<FindPanel>(window, cx);
        workspace.active_pane().clone()
    });
    for _ in 0..3 {
        cx.dispatch_action(menu::SelectNext);
    }
    cx.dispatch_action(menu::SecondaryConfirm);
    cx.run_until_parked();
    let target = workspace.read_with(&cx, |workspace, cx| {
        let target = workspace.active_item_as::<Editor>(cx).expect("target");
        assert_eq!(target.read(cx).text(cx), "词");
        workspace.active_pane().clone()
    });
    assert_ne!(origin, target);
    origin
        .update_in(&mut cx, |pane, window, cx| {
            pane.close_active_item(&Default::default(), window, cx)
        })
        .await
        .expect("close source");
    cx.run_until_parked();
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.go_back(target.downgrade(), window, cx)
        })
        .await
        .expect("go back in split");
    cx.run_until_parked();
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("restored source");
    editor.update(&mut cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        assert_eq!(editor.text(cx), "🙂 词 词");
        assert_eq!(
            editor
                .selections
                .newest::<MultiBufferOffset>(&snapshot)
                .head()
                .0,
            "🙂 词".len()
        );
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
        let ResultSource::Text(query) = &panel.tabs.get(panel.active).expect("active tab").source
        else {
            panic!("expected an editable search");
        };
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

fn prepare_cross_pane_jump(
    workspace: &Entity<Workspace>,
    panel: &Entity<FindPanel>,
    cx: &mut VisualTestContext,
) -> (Entity<Editor>, Entity<Editor>, NavigationResults) {
    cx.update_global(|store: &mut SettingsStore, cx| {
        store.update_user_settings(cx, |settings| {
            settings.workspace.reveal_if_open = Some(true);
        });
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let results = navigation_results(workspace, panel, cx);
    let (source, target, results) = workspace.update_in(cx, |workspace, window, cx| {
        let source = workspace.active_item_as::<Editor>(cx).expect("source");
        let hit = results
            .checked(cx)
            .expect("results")
            .get(1)
            .expect("second file")
            .clone();
        let pane = workspace.split_pane(
            workspace.active_pane().clone(),
            workspace::SplitDirection::Right,
            window,
            cx,
        );
        let target = workspace.open_project_item::<Editor>(
            Some(pane),
            hit.buffer.clone(),
            true,
            true,
            true,
            false,
            window,
            cx,
        );
        (
            source,
            target,
            results.select([hit], cx).expect("target only"),
        )
    });
    cx.run_until_parked();
    target.update(cx, |editor, cx| editor.create_nav_history_entry(cx));
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.activate_item(&source, true, true, window, cx));
    });
    cx.run_until_parked();
    (source, target, results)
}

async fn navigate_active_pane(
    workspace: &Entity<Workspace>,
    forward: bool,
    cx: &mut VisualTestContext,
) {
    workspace
        .update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().downgrade();
            if forward {
                workspace.go_forward(pane, window, cx)
            } else {
                workspace.go_back(pane, window, cx)
            }
        })
        .await
        .expect("history navigation");
    cx.run_until_parked();
}

fn active_selection(
    workspace: &Entity<Workspace>,
    expected: &Entity<Editor>,
    cx: &mut VisualTestContext,
) -> std::ops::Range<usize> {
    workspace.update_in(cx, |workspace, window, cx| {
        let actual = workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor");
        assert_eq!(&actual, expected, "must activate the original editor");
        assert!(actual.focus_handle(cx).is_focused(window));
        actual.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selection = editor.selections.newest::<MultiBufferOffset>(&snapshot);
            selection.start.0..selection.end.0
        })
    })
}

#[gpui::test]
async fn find_panel_reveals_open_target_and_preserves_both_pane_histories(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    source.update(&mut cx, |editor, _| editor.set_collapse_matches(true));
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0.."词".len()
    );
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &source, &mut cx).end,
        "🙂 词".len()
    );
    navigate_active_pane(&workspace, true, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &target, &mut cx).end,
        "词".len()
    );
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &source, &mut cx).end,
        "🙂 词".len()
    );
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(workspace.panes().len(), 2);
        for pane in workspace.panes() {
            assert_eq!(
                pane.read(cx).items_len(),
                1,
                "must not duplicate either tab"
            );
        }
        assert!(workspace.activate_item(&target, true, true, window, cx));
    });
    cx.run_until_parked();
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0..0,
        "the earlier target history survives"
    );
}

#[gpui::test]
async fn find_panel_revealed_target_can_return_after_the_source_pane_closes(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0.."词".len()
    );
    pane.update_in(&mut cx, |pane, window, cx| {
        pane.close_active_item(&Default::default(), window, cx)
    })
    .await
    .expect("close the source pane");
    drop(source);
    drop(pane);
    cx.run_until_parked();
    navigate_active_pane(&workspace, false, &mut cx).await;
    let reopened = workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 1);
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("reopened source");
        assert_eq!(editor.read(cx).text(cx), "🙂 词 词");
        editor
    });
    assert_eq!(
        active_selection(&workspace, &reopened, &mut cx).end,
        "🙂 词".len()
    );
    navigate_active_pane(&workspace, true, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &target, &mut cx).end,
        "词".len()
    );
}

#[gpui::test]
async fn find_panel_ordinary_semantic_reveal_respects_collapse_matches(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    source
        .update_in(&mut cx, |editor, window, cx| {
            editor.set_collapse_matches(true);
            let hit = results
                .checked(cx)
                .expect("valid results")
                .first()
                .expect("target")
                .clone();
            editor.open_semantic_location(hit, results, false, window, cx)
        })
        .await
        .expect("jump to the open editor");
    cx.run_until_parked();
    assert_eq!(active_selection(&workspace, &target, &mut cx), 0..0);
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &source, &mut cx).end,
        "🙂 词".len()
    );
    navigate_active_pane(&workspace, true, &mut cx).await;
    assert_eq!(active_selection(&workspace, &target, &mut cx), 0..0);
}

#[gpui::test]
async fn find_panel_reveal_disabled_keeps_the_jump_in_the_original_pane(cx: &mut TestAppContext) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    cx.update_global(|store: &mut SettingsStore, cx| {
        store.update_user_settings(cx, |settings| {
            settings.workspace.reveal_if_open = Some(false);
        });
    });
    let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.active_pane(), &pane);
        let revealed = workspace.active_item_as::<Editor>(cx).expect("local file");
        assert_ne!(revealed, target);
        assert_eq!(revealed.read(cx).text(cx), "词");
    });
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(
        active_selection(&workspace, &source, &mut cx).end,
        "🙂 词".len()
    );
}

#[gpui::test]
async fn find_panel_revealed_target_never_reactivates_an_origin_moved_to_another_window(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    let (pane, project) = workspace.read_with(&cx, |workspace, _| {
        (workspace.active_pane().clone(), workspace.project().clone())
    });
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0.."词".len()
    );

    let state = workspace.read_with(&cx, |workspace, _| workspace.app_state().clone());
    let other_window = cx.add_window(|window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project, state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });
    let other_workspace = other_window
        .read_with(&cx, |multi, _| multi.workspace().clone())
        .expect("second workspace");
    let mut other_cx = VisualTestContext::from_window(other_window.into(), &cx);
    let moved = pane.update_in(&mut cx, |pane, window, cx| {
        pane.take_active_item(window, cx).expect("detach source")
    });
    other_workspace.update_in(&mut other_cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(moved, None, true, window, cx);
    });
    other_cx.run_until_parked();
    source.update_in(&mut other_cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([MultiBufferOffset(0)..MultiBufferOffset(0)]);
        });
    });
    navigate_active_pane(&workspace, false, &mut cx).await;
    let reopened = workspace.read_with(&cx, |workspace, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("local source");
        assert_ne!(
            editor, source,
            "the live item now belongs to another workspace"
        );
        assert_eq!(editor.read(cx).text(cx), "🙂 词 词");
        editor
    });
    assert_eq!(
        active_selection(&workspace, &reopened, &mut cx).end,
        "🙂 词".len()
    );
    assert_eq!(
        active_selection(&other_workspace, &source, &mut other_cx),
        0..0
    );
}

#[gpui::test]
async fn find_panel_an_explicit_split_keeps_its_copy_of_reveal_history_local(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0.."词".len()
    );
    let split = workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.split_and_clone(
                workspace.active_pane().clone(),
                workspace::SplitDirection::Right,
                window,
                cx,
            )
        })
        .await
        .expect("split with a copy of the target history");
    cx.run_until_parked();
    navigate_active_pane(&workspace, false, &mut cx).await;
    let local = workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.active_pane(),
            &split,
            "the copied history belongs to the new split"
        );
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("split source");
        assert_ne!(editor, source);
        assert_eq!(editor.read(cx).text(cx), "🙂 词 词");
        editor
    });
    assert_eq!(
        active_selection(&workspace, &local, &mut cx).end,
        "🙂 词".len()
    );
}

#[gpui::test]
async fn find_panel_disabled_source_history_does_not_transfer_an_older_entry(
    cx: &mut TestAppContext,
) {
    let (mut cx, workspace, panel) = setup(cx).await;
    let (source, target, results) = prepare_cross_pane_jump(&workspace, &panel, &mut cx);
    let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());
    source.update(&mut cx, |editor, cx| editor.create_nav_history_entry(cx));
    pane.update(&mut cx, |pane, _| pane.disable_history());
    pin(&workspace, results, &mut cx);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        active_selection(&workspace, &target, &mut cx),
        0.."词".len()
    );
    pane.update(&mut cx, |pane, _| {
        pane.enable_history();
        assert!(
            pane.can_navigate_backward(),
            "an older entry was stolen by another pane"
        );
    });
    navigate_active_pane(&workspace, false, &mut cx).await;
    assert_eq!(active_selection(&workspace, &target, &mut cx), 0..0);
}
