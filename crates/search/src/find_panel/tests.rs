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
