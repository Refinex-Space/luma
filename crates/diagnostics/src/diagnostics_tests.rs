use super::*;
use collections::{HashMap, HashSet};
use editor::{
    DisplayPoint, EditorSettings, Inlay, MultiBufferOffset,
    actions::{GoToDiagnostic, GoToPreviousDiagnostic, Hover, MoveToBeginning},
    display_map::DisplayRow,
    test::{
        editor_content_with_blocks, editor_lsp_test_context::EditorLspTestContext,
        editor_test_context::EditorTestContext,
    },
};
use gpui::{TestAppContext, VisualTestContext};
use indoc::indoc;
use language::{BufferId, Diagnostic, DiagnosticEntryRef, DiagnosticSourceKind, Rope};
use lsp::LanguageServerId;
use pretty_assertions::assert_eq;
use project::{
    FakeFs,
    project_settings::{GoToDiagnosticSeverity, GoToDiagnosticSeverityFilter},
};
use rand::{Rng, rngs::StdRng, seq::IteratorRandom as _};
use serde_json::json;
use settings::SettingsStore;
use std::{
    env,
    path::{Path, PathBuf},
    str::FromStr,
};
use unindent::Unindent as _;
use util::{RandomCharIter, path, post_inc, rel_path::rel_path};
use workspace::MultiWorkspace;

#[ctor::ctor(unsafe)]
fn init_logger() {
    zlog::init_test();
}

async fn diagnostic_status_context(cx: &mut TestAppContext) -> EditorLspTestContext {
    init_test(cx);
    let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
    cx.set_state("fn ˇmain() {}");
    cx.simulate_accessibility_activation();
    let workspace = cx.workspace.clone();
    workspace.update_in(&mut cx.cx.cx, |workspace, window, cx| {
        let toolbar = cx.new(|_| ToolbarControls::new());
        workspace
            .active_pane()
            .read(cx)
            .toolbar()
            .clone()
            .update(cx, |bar, cx| {
                bar.add_item(toolbar, window, cx);
            });
        let indicator = cx.new(|cx| items::DiagnosticIndicator::new(workspace, cx));
        workspace.status_bar().update(cx, |bar, cx| {
            bar.add_right_item(indicator, window, cx);
        });
    });
    cx.run_until_parked();
    cx
}

fn publish_diagnostic_status(
    cx: &mut EditorLspTestContext,
    severity: Option<lsp::DiagnosticSeverity>,
) {
    publish_report(
        cx,
        severity.map(|severity| lsp::Diagnostic {
            severity: Some(severity),
            message: lsp::DiagnosticMessage::from("reported finding"),
            ..Default::default()
        }),
    );
}

fn publish_report(cx: &mut EditorLspTestContext, diagnostic: Option<lsp::Diagnostic>) {
    let server_id = cx.lsp.server.server_id();
    let uri = cx.buffer_lsp_url.clone();
    let diagnostics = diagnostic
        .into_iter()
        .map(|mut diagnostic| {
            diagnostic.range = lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 7));
            diagnostic
        })
        .collect();
    cx.update_editor(|editor, _, cx| {
        let store = editor.project().expect("project").read(cx).lsp_store();
        store.update(cx, |store, cx| {
            store
                .update_diagnostics(
                    server_id,
                    lsp::PublishDiagnosticsParams {
                        uri,
                        version: None,
                        diagnostics,
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .expect("publish diagnostics")
        })
    });
    cx.run_until_parked();
}

fn assert_diagnostic_block(editor: &Entity<Editor>, cx: &mut VisualTestContext) {
    // The accessibility tree is built by the real window. Drawing an isolated
    // editor a second time would bypass the root of that tree.
    editor.update_in(cx, |editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        assert!(editor.display_text(cx).contains("fn main() {}"));
        assert_eq!(
            snapshot
                .blocks_in_range(DisplayRow(0)..DisplayRow(snapshot.max_point().row().0 + 1))
                .filter(|(_, block)| matches!(block, editor::display_map::Block::Custom(_)))
                .count(),
            1
        );
        assert!(
            snapshot
                .buffer_snapshot()
                .diagnostics_in_range::<MultiBufferOffset>(
                    MultiBufferOffset(0)..snapshot.buffer_snapshot().len()
                )
                .any(|entry| entry.diagnostic.message.as_str() == "reported finding")
        );
    });
}

fn diagnostic_labels(cx: &mut VisualTestContext) -> Vec<String> {
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.update(|window, _| {
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
        tree["nodes"]
            .as_object()
            .expect("nodes")
            .values()
            .filter_map(|node| node["aria"]["label"].as_str().map(str::to_string))
            .collect()
    })
}

fn assert_diagnostic_labels(cx: &mut VisualTestContext, expected: &[&str]) {
    let labels = diagnostic_labels(cx);
    for expected in expected {
        assert!(
            labels.iter().any(|label| label == expected),
            "{expected} missing in {labels:?}"
        );
    }
}

fn diagnostic_editor(cx: &EditorLspTestContext) -> Entity<Editor> {
    cx.read(|app| {
        let editor = cx
            .workspace
            .read(app)
            .active_item_as::<Editor>(app)
            .expect("excerpt editor");
        assert_ne!(editor.entity_id(), cx.editor.entity_id());
        editor
    })
}

fn click_show_warnings(cx: &mut VisualTestContext) {
    let show = test_layout::bounds(cx, "diagnostics-show-warnings");
    cx.simulate_click(show.center(), gpui::Modifiers::none());
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
}

#[gpui::test]
async fn problems_panel_action_opens_the_dock_and_preserves_the_editor(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    let editor = cx.editor.clone();
    cx.update(|window, cx| {
        let action = cx
            .build_action("diagnostics::ToggleProblems", None)
            .expect("Problems action");
        window.dispatch_action(action, cx);
    });
    cx.run_until_parked();
    cx.update_workspace(|workspace, window, cx| {
        assert_eq!(
            workspace.active_item_as::<Editor>(cx).as_ref(),
            Some(&editor)
        );
        assert!(
            window
                .context_stack()
                .iter()
                .any(|context| context.contains("ProblemsPanel"))
        );
    });
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("1:4 reported finding"))
    );
    cx.assert_editor_state("fn ˇmain() {}");
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    cx.dispatch_action(Deploy);
    cx.run_until_parked();
    assert_ne!(diagnostic_editor(&cx).entity_id(), editor.entity_id());
}

fn problem(
    severity: lsp::DiagnosticSeverity,
    message: &str,
    row: u32,
    start: u32,
    end: u32,
) -> lsp::Diagnostic {
    lsp::Diagnostic {
        severity: Some(severity),
        message: lsp::DiagnosticMessage::from(message.to_owned()),
        range: lsp::Range::new(lsp::Position::new(row, start), lsp::Position::new(row, end)),
        ..Default::default()
    }
}

fn publish_problems(
    cx: &mut EditorLspTestContext,
    uri: lsp::Uri,
    diagnostics: Vec<lsp::Diagnostic>,
) {
    let server_id = cx.lsp.server.server_id();
    let store = cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).lsp_store());
    cx.update(|_, cx| {
        store.update(cx, |store, cx| {
            store
                .update_diagnostics(
                    server_id,
                    lsp::PublishDiagnosticsParams {
                        uri,
                        version: None,
                        diagnostics,
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .expect("publish real report");
        });
    });
    cx.run_until_parked();
}

async fn closed_problem(cx: &mut EditorLspTestContext) -> (Entity<Project>, ProjectPath) {
    let project = cx.update_workspace(|workspace, _, _| workspace.project().clone());
    let path = EditorLspTestContext::root_path().join("file.rs");
    let fs = cx.read(|cx| project.read(cx).fs().as_fake());
    fs.insert_file(&path, b"// unopened\nfn broken() {}\n".to_vec())
        .await;
    cx.run_until_parked();
    let uri = lsp::Uri::from_file_path(&path).expect("file URI");
    assert_ne!(uri, cx.buffer_lsp_url);
    publish_problems(
        cx,
        uri,
        vec![problem(
            lsp::DiagnosticSeverity::WARNING,
            "unused function",
            1,
            3,
            9,
        )],
    );
    let path = cx.read(|cx| {
        project
            .read(cx)
            .find_project_path(&path, cx)
            .expect("sibling in project")
    });
    cx.read(|cx| assert!(project.read(cx).get_open_buffer(&path, cx).is_none()));
    (project, path)
}

#[gpui::test]
async fn problems_panel_groups_and_opens_only_the_chosen_closed_document(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let (project, sibling) = closed_problem(&mut cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.simulate_resize(gpui::size(px(490.), px(480.)));
    cx.dispatch_action(ToggleProblems);
    let labels = diagnostic_labels(&mut cx);
    assert!(
        labels
            .iter()
            .any(|label| label.contains("dir/file.rs 1:4 reported finding"))
    );
    assert!(!labels.iter().any(|label| label.contains("unused function")));
    let current = cx
        .debug_bounds("problems-current")
        .expect("Current file scope");
    let tab = cx.debug_bounds("problems-project").expect("Project scope");
    let count = cx
        .debug_bounds("problems-scope-count")
        .expect("current file count");
    assert!(current.contains(&count.center()));
    assert!(labels.contains(&format!("{} (1)", ui::t("Current File"))));
    cx.simulate_click(tab.center(), gpui::Modifiers::none());
    let labels = diagnostic_labels(&mut cx);
    assert_eq!(cx.debug_bounds("problems-current"), Some(current));
    assert_eq!(cx.debug_bounds("problems-project"), Some(tab));
    let count = cx
        .debug_bounds("problems-scope-count")
        .expect("project count");
    assert!(tab.contains(&count.center()));
    assert!(labels.contains(&format!("{} (2)", ui::t("Project"))));
    assert!(
        labels
            .iter()
            .any(|label| label.contains("file.rs 2:4 unused function"))
    );
    cx.read(|cx| assert!(project.read(cx).get_open_buffer(&sibling, cx).is_none()));
    let row = cx
        .debug_bounds("problem-3")
        .expect("closed file diagnostic");
    assert!(row.left() >= px(0.) && row.right() <= px(490.));
    cx.simulate_click(row.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let active = cx.update_workspace(|workspace, window, cx| {
        assert_eq!(workspace.active_project_path(cx), Some(sibling.clone()));
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("selected file");
        assert!(editor.focus_handle(cx).is_focused(window));
        editor
    });
    cx.update(|_, cx| {
        active.update(cx, |editor, cx| {
            let selection = editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx));
            assert_eq!(
                selection.start..selection.end,
                Point::new(1, 3)..Point::new(1, 9)
            );
        })
    });
    cx.dispatch_action(workspace::GoBack);
    cx.run_until_parked();
    cx.assert_editor_state("fn ˇmain() {}");
}

#[gpui::test]
async fn problems_panel_resolves_zero_width_diagnostics_when_a_document_reopens(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    let (project, sibling) = closed_problem(&mut cx).await;
    let absolute = cx.read(|cx| {
        project
            .read(cx)
            .absolute_path(&sibling, cx)
            .expect("sibling path")
    });
    publish_problems(
        &mut cx,
        lsp::Uri::from_file_path(&absolute).expect("file URI"),
        vec![problem(
            lsp::DiagnosticSeverity::ERROR,
            "missing identifier",
            1,
            3,
            3,
        )],
    );
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectChild);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("2:4 missing identifier"))
    );
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let editor = cx.update_workspace(|workspace, _, cx| {
        assert_eq!(workspace.active_project_path(cx), Some(sibling.clone()));
        workspace
            .active_item_as::<Editor>(cx)
            .expect("reopened file")
    });
    cx.update(|_, cx| {
        editor.update(cx, |editor, cx| {
            let selection = editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx));
            assert_eq!(
                selection.start..selection.end,
                Point::new(1, 3)..Point::new(1, 4)
            );
        })
    });
    let closed = editor.downgrade();
    cx.update(|_, _| drop(editor));
    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: Some(workspace::SaveIntent::Skip),
        close_pinned: true,
    });
    cx.run_until_parked();
    cx.update_workspace(|workspace, _, cx| {
        assert!(workspace.active_project_path(cx).as_ref() != Some(&sibling));
        assert_eq!(workspace.items_of_type::<Editor>(cx).count(), 1);
    });
    // Flush the previous tab's pending diagnostics and release callbacks.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(
        closed.upgrade().is_none(),
        "the closed editor is still retained"
    );
    cx.read(|cx| assert!(project.read(cx).get_open_buffer(&sibling, cx).is_none()));
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectFirst);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.update_workspace(|workspace, _, cx| {
        assert_eq!(workspace.active_project_path(cx), Some(sibling));
    });
}

#[gpui::test]
async fn problems_panel_severity_order_and_unicode_location(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.set_state("fn ˇmain() {\n    let label = \"😀\"; missing();\n}");
    let start = "    let label = \"😀\"; ".encode_utf16().count() as u32;
    let uri = cx.buffer_lsp_url.clone();
    publish_problems(
        &mut cx,
        uri,
        vec![
            problem(lsp::DiagnosticSeverity::WARNING, "unused main", 0, 3, 7),
            problem(
                lsp::DiagnosticSeverity::ERROR,
                "unknown function",
                1,
                start,
                start + 7,
            ),
        ],
    );
    cx.dispatch_action(ToggleProblems);
    let labels = diagnostic_labels(&mut cx);
    let label = format!("2:{} unknown function", start + 1);
    assert!(labels.iter().any(|item| item.contains(&label)));
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.assert_editor_state("fn main() {\n    let label = \"😀\"; «missingˇ»();\n}");
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectNext);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.assert_editor_state("fn «mainˇ»() {\n    let label = \"😀\"; missing();\n}");
}

#[gpui::test]
async fn problems_panel_invalidates_removed_selections_and_refreshes_when_reopened(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.dispatch_action(ToggleProblems);
    assert_diagnostic_labels(&mut cx, &[ui::t("No problems")]);
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("1:4 reported finding"))
    );
    let uri = cx.buffer_lsp_url.clone();
    publish_problems(
        &mut cx,
        uri,
        vec![problem(
            lsp::DiagnosticSeverity::WARNING,
            "new report",
            0,
            0,
            2,
        )],
    );
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.assert_editor_state("fn ˇmain() {}");
    cx.dispatch_action(menu::SelectFirst);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.assert_editor_state("«fnˇ» main() {}");
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::Cancel);
    publish_diagnostic_status(&mut cx, None);
    cx.dispatch_action(ToggleProblems);
    assert_diagnostic_labels(&mut cx, &[ui::t("No problems")]);
    assert!(cx.debug_bounds("problem-1").is_none());
}

#[gpui::test]
async fn problems_panel_default_keys_switch_scope_and_return_focus(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let (_project, _sibling) = closed_problem(&mut cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.update(|_, cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("default keymap");
        cx.bind_keys(bindings);
        assert!(cx.build_action("code_quality::ToggleFocus", None).is_ok());
    });
    let keys = if cfg!(target_os = "macos") {
        "cmd-6"
    } else {
        "alt-6"
    };
    cx.simulate_keystrokes(keys);
    cx.run_until_parked();
    assert!(cx.debug_bounds("problem-1").is_some());
    assert!(cx.debug_bounds("problem-3").is_none());
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert!(cx.debug_bounds("problem-3").is_some());
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert!(cx.debug_bounds("problem-3").is_none());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let editor = cx.editor.clone();
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    cx.simulate_keystrokes(keys);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.assert_editor_state("fn «mainˇ»() {}");
    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: Some(workspace::SaveIntent::Skip),
        close_pinned: true,
    });
    cx.run_until_parked();
    assert_diagnostic_labels(&mut cx, &[ui::t("No active file")]);
}

#[gpui::test]
async fn problems_panel_cancel_prevents_a_pending_file_from_stealing_focus(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    closed_problem(&mut cx).await;
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectChild);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("unused function"))
    );
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(menu::Confirm), cx);
        window.dispatch_action(Box::new(menu::Cancel), cx);
    });
    cx.run_until_parked();
    let editor = cx.editor.clone();
    cx.update_workspace(|workspace, window, cx| {
        assert_eq!(
            workspace.active_item_as::<Editor>(cx).as_ref(),
            Some(&editor)
        );
        assert_eq!(workspace.items_of_type::<Editor>(cx).count(), 1);
        assert!(editor.focus_handle(cx).is_focused(window));
    });
    cx.assert_editor_state("fn ˇmain() {}");
}

#[gpui::test]
async fn problems_panel_removes_a_deleted_diagnostic_file_without_recreating_it(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    let (project, path) = closed_problem(&mut cx).await;
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectChild);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("unused function"))
    );
    let (fs, absolute) = cx.read(|cx| {
        let project = project.read(cx);
        (
            project.fs().clone(),
            project.absolute_path(&path, cx).expect("fixture"),
        )
    });
    fs.remove_file(&absolute, project::RemoveOptions::default())
        .await
        .expect("remove fixture");
    cx.executor().advance_clock(project::FS_WATCH_LATENCY);
    cx.run_until_parked();
    assert!(cx.debug_bounds("problem-1").is_none());
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert!(!fs.is_file(&absolute).await);
    cx.read(|cx| assert!(project.read(cx).get_open_buffer(&path, cx).is_none()));
}

#[gpui::test]
async fn problems_panel_revokes_private_closed_file_before_opening(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let (project, sibling) = closed_problem(&mut cx).await;
    cx.dispatch_action(ToggleProblems);
    cx.dispatch_action(menu::SelectChild);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("unused function"))
    );
    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"private_files":["**/file.rs"]}"#, cx)
                .expect("revoke access");
        });
        let project = project.read(cx);
        assert_eq!(
            project
                .lsp_store()
                .read(cx)
                .published_diagnostics_for_path(project, &sibling, cx)
                .count(),
            0
        );
    });
    cx.run_until_parked();
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains("unused function"))
    );
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.read(|cx| assert!(project.read(cx).get_open_buffer(&sibling, cx).is_none()));
    cx.assert_editor_state("fn ˇmain() {}");
}

#[gpui::test]
async fn project_diagnostics_empty_is_not_workspace_success(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.dispatch_action(Deploy);
    cx.simulate_resize(gpui::size(px(440.), px(460.)));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No diagnostic reports available")]);
    cx.read(|app| {
        let project = cx.workspace.read(app).project().read(app);
        let status = DiagnosticStatus::project(
            project,
            published_summary(project, app),
            true,
            &ExcerptRefresh::Idle,
            app,
        );
        assert!(matches!(
            status.icon,
            Some((IconName::Circle, Color::Muted))
        ));
    });
    assert!(
        cx.debug_bounds("ICON-Check").is_none(),
        "no report must not produce a success checkmark"
    );
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::HINT));
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No errors or warnings reported")]);
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("No diagnostic reports available"))),
        "project tab and indicator must agree about retained reports"
    );
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("No problems in workspace")))
    );
}

#[gpui::test]
async fn diagnostic_indicator_distinguishes_absence_and_checking(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let assert_indicator = |cx: &mut VisualTestContext, message: &str| {
        let labels = diagnostic_labels(cx);
        let title = ui::t("Project Diagnostics");
        let expected = format!("{title} · {message}");
        assert!(
            labels.iter().any(|label| label.starts_with(&expected)),
            "{labels:?}"
        );
        assert!(
            !labels
                .iter()
                .any(|label| label == "Project diagnostics: no problems")
        );
    };
    assert_indicator(&mut cx, ui::t("No diagnostic reports available"));
    let server_id = cx.lsp.server.server_id();
    let store =
        cx.update_editor(|editor, _, cx| editor.project().expect("project").read(cx).lsp_store());
    store.update(&mut cx.cx.cx, |store, cx| {
        store.disk_based_diagnostics_started(server_id, cx)
    });
    assert_indicator(&mut cx, ui::t("Checking for problems…"));
    store.update(&mut cx.cx.cx, |store, cx| {
        store.disk_based_diagnostics_finished(server_id, cx)
    });
    assert_indicator(&mut cx, ui::t("No diagnostic reports available"));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    let labels = diagnostic_labels(&mut cx);
    assert!(
        !labels
            .iter()
            .any(|label| label.contains(ui::t("No errors or warnings reported"))),
        "{labels:?}"
    );
    cx.executor()
        .advance_clock(DIAGNOSTICS_SUMMARY_UPDATE_DEBOUNCE);
    assert_indicator(&mut cx, ui::t("Latest published diagnostics"));
}

#[gpui::test(iterations = 5)]
async fn diagnostic_indicator_drops_a_message_cleared_before_debounce(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    publish_diagnostic_status(&mut cx, None);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let labels = diagnostic_labels(&mut cx);
    assert!(
        !labels.iter().any(|label| label == "reported finding"),
        "{labels:?}"
    );
}

#[gpui::test]
async fn diagnostic_indicator_same_cursor_redraw_keeps_the_publication_deadline(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE / 2);
    cx.update_editor(|_, _, cx| cx.notify());
    cx.run_until_parked();
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label == "reported finding")
    );
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE / 2);
    assert_diagnostic_labels(&mut cx, &["reported finding"]);

    publish_diagnostic_status(&mut cx, None);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE / 2);
    cx.update_editor(|_, _, cx| cx.notify());
    assert_diagnostic_labels(&mut cx, &["reported finding"]);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE / 2);
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label == "reported finding")
    );
}

#[gpui::test]
async fn buffer_diagnostics_hidden_warnings_can_be_restored(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(false)));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.simulate_resize(gpui::size(px(440.), px(460.)));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let diagnostics = cx.read(|app| {
        cx.workspace
            .read(app)
            .active_item_as::<BufferDiagnosticsEditor>(app)
            .expect("file diagnostics")
    });
    cx.update(|window, cx| {
        assert!(diagnostics.focus_handle(cx).contains_focused(window, cx));
        assert!(!diagnostics.read(cx).include_warnings);
        assert_eq!(diagnostics.read(cx).summary().warning_count, 1);
    });
    let hidden = [
        ui::t("Show 1 warning"),
        ui::t("No errors reported. Warnings hidden."),
        ui::t("Include Warnings"),
    ];
    assert_diagnostic_labels(&mut cx, &hidden);
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label == "reported finding"),
        "a hidden warning must not leak from the previous editor into the status bar"
    );
    cx.dispatch_action(ToggleWarnings);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    cx.run_until_parked();
    let editor = diagnostic_editor(&cx);
    assert_diagnostic_block(&editor, &mut cx);
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    cx.dispatch_action(ToggleWarnings);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &hidden);
    cx.update(|window, cx| assert!(diagnostics.focus_handle(cx).is_focused(window)));
    click_show_warnings(&mut cx);
    assert_diagnostic_block(&editor, &mut cx);
}

#[gpui::test]
async fn project_diagnostics_hidden_warning_recovery_preserves_unsaved_text(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(true)));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.dispatch_action(Deploy);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    assert_diagnostic_block(&editor, &mut cx);
    cx.dispatch_action(ToggleWarnings);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(
        &mut cx,
        &[
            ui::t("Show 1 warning"),
            ui::t("No errors reported. Warnings hidden."),
        ],
    );
    click_show_warnings(&mut cx);
    assert_diagnostic_block(&editor, &mut cx);
    assert_eq!(cx.buffer_text(), "fn main() {}");
}

#[gpui::test(iterations = 5)]
async fn project_diagnostics_refresh_cancel_and_retry_keep_reports(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.dispatch_action(Deploy);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    assert_diagnostic_block(&editor, &mut cx);
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    assert_diagnostic_labels(&mut cx, &[ui::t("Stop Diagnostics Update")]);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Refreshing diagnostics…")))
    );
    assert_diagnostic_block(&editor, &mut cx);
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Diagnostics refresh stopped")))
    );
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Diagnostics refresh stopped")))
    );
    assert_diagnostic_block(&editor, &mut cx);
}

#[gpui::test]
async fn buffer_diagnostics_observes_empty_report_and_server_shutdown(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    publish_diagnostic_status(&mut cx, None);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No errors or warnings reported")]);
    let store =
        cx.update_editor(|editor, _, cx| editor.project().expect("project").read(cx).lsp_store());
    let server_id = cx.lsp.server.server_id();
    store.update(&mut cx.cx.cx, |store, cx| {
        store.disk_based_diagnostics_started(server_id, cx)
    });
    assert_diagnostic_labels(
        &mut cx,
        &[
            ui::t("Checking for problems…"),
            ui::t("Refresh Diagnostics"),
        ],
    );
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label == ui::t("Stop Diagnostics Update"))
    );
    store.update(&mut cx.cx.cx, |store, cx| {
        store.stop_all_language_servers(cx)
    });
    cx.run_until_parked();
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No diagnostic reports available")]);
}

#[gpui::test]
async fn buffer_diagnostics_receives_first_report_while_focused(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(true)));
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    assert_diagnostic_block(&editor, &mut cx);
    publish_diagnostic_status(&mut cx, None);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No errors or warnings reported")]);
    assert!(cx.read(|app| editor.read(app).is_empty(app)));
}

#[gpui::test(iterations = 5)]
async fn buffer_diagnostics_stop_during_filter_does_not_retain_stale_blocks(
    cx: &mut TestAppContext,
) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(true)));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    assert_diagnostic_block(&editor, &mut cx);
    cx.dispatch_action(ToggleWarnings);
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Diagnostics refresh stopped")))
    );
    publish_diagnostic_status(&mut cx, None);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert!(
        cx.read(|app| editor.read(app).is_empty(app)),
        "old warning must be removed even when the filter refresh was cancelled"
    );
}

#[gpui::test]
async fn buffer_diagnostics_unrelated_server_does_not_resume_refresh(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    let store =
        cx.update_editor(|editor, _, cx| editor.project().expect("project").read(cx).lsp_store());
    store.update(&mut cx.cx.cx, |store, cx| {
        store.disk_based_diagnostics_started(LanguageServerId(11), cx);
        store.disk_based_diagnostics_finished(LanguageServerId(11), cx);
    });
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("Diagnostics refresh stopped")]);
}

#[gpui::test]
async fn buffer_diagnostics_file_link_returns_to_source_with_enter(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.simulate_resize(gpui::size(px(340.), px(440.)));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No diagnostic reports available")]);
    cx.update(|window, cx| window.focus_next(cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").expect("enter"),
    });
    cx.run_until_parked();
    assert_eq!(
        cx.read(|app| cx.workspace.read(app).active_item_as::<Editor>(app)),
        Some(cx.editor.clone())
    );
}

#[gpui::test]
async fn buffer_diagnostics_warning_button_returns_focus_to_editor(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(false)));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("Show 1 warning")]);
    let editor = diagnostic_editor(&cx);
    cx.update(|window, cx| {
        window.focus_next(cx);
        window.focus_next(cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").expect("enter"),
    });
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_block(&editor, &mut cx);
    cx.update(|window, cx| {
        assert!(
            editor.focus_handle(cx).is_focused(window),
            "the recovery button disappeared and should return keyboard focus to the result"
        )
    });
}

#[gpui::test]
async fn buffer_diagnostics_retry_when_source_becomes_available(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let workspace = cx.workspace.clone();
    let project = cx.read(|app| workspace.read(app).project().clone());
    let source_path =
        cx.update_editor(|editor, _, cx| editor.active_project_path(cx).expect("source file"));
    let path = ProjectPath {
        worktree_id: source_path.worktree_id,
        path: rel_path("dir/later.rs").into(),
    };
    workspace.update_in(&mut cx.cx.cx, |workspace, window, cx| {
        let view = cx.new(|cx| {
            BufferDiagnosticsEditor::new(path.clone(), project.clone(), None, true, window, cx)
        });
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    });
    assert_diagnostic_labels(
        &mut cx,
        &[
            ui::t("Some diagnostics could not be displayed"),
            ui::t("Refresh Diagnostics"),
        ],
    );
    let source = project
        .update(&mut cx.cx.cx, |project, cx| project.open_buffer(path, cx))
        .await
        .expect("open file");
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("No diagnostic reports available")]);
    assert!(cx.read(|app| source.read(app).file().is_some()));
}

#[gpui::test]
async fn buffer_diagnostics_pending_report_applies_on_manual_refresh(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(true)));
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    let view = cx.read(|app| {
        cx.workspace
            .read(app)
            .active_item_as::<BufferDiagnosticsEditor>(app)
            .expect("file diagnostics")
    });
    let severity = |cx: &EditorLspTestContext| {
        cx.read(|app| {
            view.read(app)
                .diagnostics
                .first()
                .map(|item| item.diagnostic.severity)
        })
    };
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::WARNING));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_eq!(severity(&cx), Some(lsp::DiagnosticSeverity::ERROR));
    cx.dispatch_action(ToggleDiagnosticsRefresh);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_eq!(severity(&cx), Some(lsp::DiagnosticSeverity::WARNING));
    cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
}

async fn check_diagnostic_report_wraps(cx: &mut TestAppContext, project: bool) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.update(|_, cx| cx.set_global(IncludeWarnings(true)));
    // The scrollable source can be much wider than the visible pane.
    cx.set_state(&format!("fn ˇmain() {{}} // {}\n", "x".repeat(210)));
    let report = |message: &'static str| {
        Some(lsp::Diagnostic {
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            message: lsp::DiagnosticMessage::from(message),
            source: Some("Analyzer".into()),
            code: Some(lsp::NumberOrString::String("python:S5795".into())),
            ..Default::default()
        })
    };
    let cases = [
        (
            "Replace this identity operator with an equality check to compare the values of the two objects.",
            2,
        ),
        ("Replace this identity operator with an equality check.", 2),
        ("Use equality to compare values.", 1),
    ];
    if project {
        cx.dispatch_action(Deploy);
    } else {
        cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    }
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    let editor = diagnostic_editor(&cx);
    let measure = |cx: &mut EditorLspTestContext, width| {
        cx.simulate_resize(gpui::size(px(width), px(720.)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let (viewport, height) = editor.update_in(&mut cx.cx.cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let block = snapshot
                .blocks_in_range(DisplayRow(0)..DisplayRow(snapshot.max_point().row().0 + 1))
                .find_map(|(_, block)| match block {
                    editor::display_map::Block::Custom(block) => block.height,
                    _ => None,
                })
                .expect("diagnostic block");
            (*editor.last_bounds().expect("editor bounds"), block)
        });
        let copy = test_layout::bounds(cx, "copy-diagnostic");
        assert!(
            copy.right() <= viewport.right(),
            "copy button {copy:?} outside {viewport:?} at {width}"
        );
        height
    };
    // Even a wide viewport retains the diagnostic renderer's 120 em cap.
    for (message, wide_rows) in cases {
        publish_report(&mut cx, report(message));
        if !project && !cx.read(|app| editor.read(app).is_empty(app)) {
            cx.dispatch_action(ToggleDiagnosticsRefresh);
        }
        cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
        let narrow = measure(&mut cx, 520.);
        let wide = measure(&mut cx, 1800.);
        assert!(narrow > wide, "narrow={narrow}, wide={wide} for {message}");
        assert_eq!(wide, wide_rows, "wide rows for {message}");
        assert_eq!(measure(&mut cx, 520.), narrow);
    }
}

#[gpui::test]
async fn project_diagnostics_wrap_long_report_on_resize(cx: &mut TestAppContext) {
    check_diagnostic_report_wraps(cx, true).await;
}

#[gpui::test]
async fn buffer_diagnostics_wrap_long_report_on_resize(cx: &mut TestAppContext) {
    check_diagnostic_report_wraps(cx, false).await;
}

#[gpui::test]
async fn buffer_diagnostics_wrap_long_file_name_for_single_file_worktree(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let name = "单个文件-availability-with-a-long-name-in-a-narrow-window.rs";
    fs.insert_tree(path!("/root"), json!({(name): "fn main() {}"}))
        .await;
    let path = Path::new(path!("/root")).join(name);
    let project = Project::test(fs, [path.as_path()], cx).await;
    let root = project.read_with(cx, |project, cx| {
        ProjectPath::root_path(
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id(),
        )
    });
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(root.clone(), cx))
        .await
        .expect("file");
    let (view, cx) = cx.add_window_view(|window, cx| {
        BufferDiagnosticsEditor::new(root, project, Some(buffer), true, window, cx)
    });
    cx.simulate_accessibility_activation();
    cx.simulate_resize(gpui::size(px(320.), px(480.)));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(cx, &[name]);
    assert!(cx.read(|app| {
        view.read(app)
            .tab_tooltip_text(app)
            .is_some_and(|title| title.contains(name))
    }));
}

#[gpui::test]
async fn diagnostic_indicator_long_message_keeps_full_accessible_name(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    cx.simulate_resize(gpui::size(px(520.), px(720.)));
    cx.run_until_parked();
    let message = "Move this trailing comment on the previous empty line.\nKeep this second line available in the tooltip.";
    publish_report(
        &mut cx,
        Some(lsp::Diagnostic {
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            message: lsp::DiagnosticMessage::from(message),
            ..Default::default()
        }),
    );
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[message]);
    let indicator = test_layout::bounds(&mut cx, "status-project-diagnostics");
    let preview = test_layout::bounds(&mut cx, "status-diagnostic-message");
    assert!(
        preview.size.width > px(100.) && preview.right() <= indicator.right(),
        "{preview:?} in {indicator:?}"
    );
}

#[gpui::test]
async fn diagnostics_refresh_shortcut_wins_in_report_editors_only(cx: &mut TestAppContext) {
    let mut cx = diagnostic_status_context(cx).await;
    let source = cx.update(|window, _| window.context_stack());
    cx.dispatch_action(buffer_diagnostics::DeployCurrentFile);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    cx.run_until_parked();
    let empty = cx.update(|window, _| window.context_stack());
    publish_diagnostic_status(&mut cx, Some(lsp::DiagnosticSeverity::ERROR));
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    cx.run_until_parked();
    let file = cx.update(|window, _| window.context_stack());
    let other_multibuffer = file
        .iter()
        .filter(|context| !context.contains("Diagnostics"))
        .cloned()
        .collect::<Vec<_>>();
    cx.dispatch_action(Deploy);
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    cx.run_until_parked();
    let project = cx.update(|window, _| window.context_stack());
    cx.update(|_, app| {
        let refresh = gpui::Keystroke::parse("ctrl-r").expect("refresh");
        for (platform, replace) in [
            ("macos", "cmd-r"),
            ("windows", "ctrl-r"),
            ("linux", "ctrl-r"),
        ] {
            let replace = gpui::Keystroke::parse(replace).expect("replace");
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                &format!("keymaps/default-{platform}.json"),
                app,
            )
            .expect("platform keymap");
            let mut keymap = gpui::Keymap::new(bindings);
            let resolve =
                |map: &gpui::Keymap, key: &gpui::Keystroke, contexts: &[gpui::KeyContext]| {
                    map.bindings_for_input(std::slice::from_ref(key), contexts)
                        .0
                        .first()
                        .unwrap_or_else(|| panic!("missing {key:?} on {platform} for {contexts:?}"))
                        .action()
                        .name()
                        .to_owned()
                };
            for contexts in [&source[..], &other_multibuffer[..]] {
                assert_eq!(
                    resolve(&keymap, &replace, contexts),
                    "buffer_search::DeployReplace",
                    "{platform} {contexts:?}"
                );
                // The macOS run action is linked by the desktop app, not this crate.
                assert!(
                    keymap
                        .bindings_for_input(std::slice::from_ref(&refresh), contexts)
                        .0
                        .iter()
                        .all(|binding| binding.action().name()
                            != "diagnostics::ToggleDiagnosticsRefresh"),
                    "{platform} {contexts:?}"
                );
            }
            for contexts in [&empty, &file, &project] {
                assert_eq!(
                    resolve(&keymap, &refresh, contexts),
                    "diagnostics::ToggleDiagnosticsRefresh",
                    "{platform} {contexts:?}"
                );
            }
            keymap.add_bindings([gpui::KeyBinding::new(
                "ctrl-r",
                ToggleWarnings,
                Some("Editor && mode == full"),
            )]);
            assert_eq!(
                resolve(&keymap, &refresh, &file),
                "diagnostics::ToggleWarnings",
                "user binding on {platform}"
            );
            assert_eq!(
                resolve(&keymap, &refresh, &empty),
                "diagnostics::ToggleDiagnosticsRefresh",
                "the editor override must leave the empty report alone on {platform}"
            );
        }
    });
    cx.update(|_, app| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            app,
        )
        .expect("default keymap");
        app.bind_keys(bindings);
    });
    cx.simulate_keystrokes("ctrl-r");
    assert_diagnostic_labels(&mut cx, &[ui::t("Stop Diagnostics Update")]);
    cx.simulate_keystrokes("ctrl-r");
    assert!(
        diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Diagnostics refresh stopped")))
    );
    cx.simulate_keystrokes("ctrl-r");
    cx.executor().advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE);
    assert_diagnostic_labels(&mut cx, &[ui::t("Refresh Diagnostics")]);
    assert!(
        !diagnostic_labels(&mut cx)
            .iter()
            .any(|label| label.contains(ui::t("Diagnostics refresh stopped")))
    );
}

#[gpui::test]
async fn test_diagnostics(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "consts.rs": "
                const a: i32 = 'a';
                const b: i32 = c;
            "
            .unindent(),

            "main.rs": "
                fn main() {
                    let x = vec![];
                    let y = vec![];
                    a(x);
                    b(y);
                    // comment 1
                    // comment 2
                    c(y);
                    d(x);
                }
            "
            .unindent(),
        }),
    )
    .await;

    let language_server_id = LanguageServerId(0);
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let uri = lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap();

    // Create some diagnostics
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.update_diagnostics(language_server_id, lsp::PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: vec![lsp::Diagnostic{
                range: lsp::Range::new(lsp::Position::new(7, 6),lsp::Position::new(7, 7)),
                severity:Some(lsp::DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from(
                    "use of moved value\nvalue used here after move",
                ),
                related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                    location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(2,8),lsp::Position::new(2,9))),
                    message: "move occurs because `y` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                },
                lsp::DiagnosticRelatedInformation {
                    location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(4,6),lsp::Position::new(4,7))),
                    message: "value moved here".to_string()
                },
                ]),
                ..Default::default()
            },
            lsp::Diagnostic{
                range: lsp::Range::new(lsp::Position::new(8, 6),lsp::Position::new(8, 7)),
                severity:Some(lsp::DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from(
                    "use of moved value\nvalue used here after move",
                ),
                related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                    location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(1,8),lsp::Position::new(1,9))),
                    message: "move occurs because `x` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                },
                lsp::DiagnosticRelatedInformation {
                    location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(3,6),lsp::Position::new(3,7))),
                    message: "value moved here".to_string()
                },
                ]),
                ..Default::default()
            }
            ],
            version: None
        }, None, DiagnosticSourceKind::Pushed, &[], cx).unwrap();
    });

    // Open the project diagnostics view while there are already diagnostics.
    let diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    let editor = diagnostics.update(cx, |diagnostics, _| diagnostics.editor.clone());

    diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.rs
             § -----
             fn main() {
                 let x = vec![];
             § move occurs because `x` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 let y = vec![];
             § move occurs because `y` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 a(x); § value moved here (back)
                 b(y); § value moved here (back)
                 // comment 1
                 // comment 2
                 c(y);
             § use of moved value
             § value used here after move
             § hint: move occurs because `y` has type `Vec<char>`, which does not
             § implement the `Copy` trait
                 d(x);
             § use of moved value
             § value used here after move
             § hint: move occurs because `x` has type `Vec<char>`, which does not
             § implement the `Copy` trait
             § hint: value moved here
             }"
        }
    );

    // Cursor is at the first diagnostic
    editor.update(cx, |editor, cx| {
        assert_eq!(
            editor
                .selections
                .display_ranges(&editor.display_snapshot(cx)),
            [DisplayPoint::new(DisplayRow(3), 8)..DisplayPoint::new(DisplayRow(3), 8)]
        );
    });

    // Diagnostics are added for another earlier path.
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_started(language_server_id, cx);
        lsp_store
            .update_diagnostics(
                language_server_id,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/consts.rs")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(
                            lsp::Position::new(0, 15),
                            lsp::Position::new(0, 15),
                        ),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from(
                            "mismatched types expected `usize`, found `char`",
                        ),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store.disk_based_diagnostics_finished(language_server_id, cx);
    });

    diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ consts.rs
             § -----
             const a: i32 = 'a'; § mismatched types expected `usize`, found `char`
             const b: i32 = c;

             § main.rs
             § -----
             fn main() {
                 let x = vec![];
             § move occurs because `x` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 let y = vec![];
             § move occurs because `y` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 a(x); § value moved here (back)
                 b(y); § value moved here (back)
                 // comment 1
                 // comment 2
                 c(y);
             § use of moved value
             § value used here after move
             § hint: move occurs because `y` has type `Vec<char>`, which does not
             § implement the `Copy` trait
                 d(x);
             § use of moved value
             § value used here after move
             § hint: move occurs because `x` has type `Vec<char>`, which does not
             § implement the `Copy` trait
             § hint: value moved here
             }"
        }
    );

    // Cursor keeps its position.
    editor.update(cx, |editor, cx| {
        assert_eq!(
            editor
                .selections
                .display_ranges(&editor.display_snapshot(cx)),
            [DisplayPoint::new(DisplayRow(8), 8)..DisplayPoint::new(DisplayRow(8), 8)]
        );
    });

    // Diagnostics are added to the first path
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_started(language_server_id, cx);
        lsp_store
            .update_diagnostics(
                language_server_id,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/consts.rs")).unwrap(),
                    diagnostics: vec![
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 15),
                                lsp::Position::new(0, 15),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::from(
                                "mismatched types expected `usize`, found `char`",
                            ),
                            ..Default::default()
                        },
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(1, 15),
                                lsp::Position::new(1, 15),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::from("unresolved name `c`"),
                            ..Default::default()
                        },
                    ],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store.disk_based_diagnostics_finished(language_server_id, cx);
    });

    diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ consts.rs
             § -----
             const a: i32 = 'a'; § mismatched types expected `usize`, found `char`
             const b: i32 = c; § unresolved name `c`

             § main.rs
             § -----
             fn main() {
                 let x = vec![];
             § move occurs because `x` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 let y = vec![];
             § move occurs because `y` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 a(x); § value moved here (back)
                 b(y); § value moved here (back)
                 // comment 1
                 // comment 2
                 c(y);
             § use of moved value
             § value used here after move
             § hint: move occurs because `y` has type `Vec<char>`, which does not
             § implement the `Copy` trait
                 d(x);
             § use of moved value
             § value used here after move
             § hint: move occurs because `x` has type `Vec<char>`, which does not
             § implement the `Copy` trait
             § hint: value moved here
             }"
        }
    );
}

#[gpui::test]
async fn test_diagnostics_with_folds(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "main.js": "
            function test() {
                return 1
            };

            tset();
            ".unindent()
        }),
    )
    .await;

    let server_id_1 = LanguageServerId(100);
    let server_id_2 = LanguageServerId(101);
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    let editor = diagnostics.update(cx, |diagnostics, _| diagnostics.editor.clone());

    // Two language servers start updating diagnostics
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_started(server_id_1, cx);
        lsp_store.disk_based_diagnostics_started(server_id_2, cx);
        lsp_store
            .update_diagnostics(
                server_id_1,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(4, 0), lsp::Position::new(4, 4)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from("no method `tset`"),
                        related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(
                                lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                                lsp::Range::new(
                                    lsp::Position::new(0, 9),
                                    lsp::Position::new(0, 13),
                                ),
                            ),
                            message: "method `test` defined here".to_string(),
                        }]),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    // The first language server finishes
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_finished(server_id_1, cx);
    });

    // Only the first language server's diagnostics are shown.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.executor().run_until_parked();
    editor.update_in(cx, |editor, window, cx| {
        editor.fold_ranges(vec![Point::new(0, 0)..Point::new(3, 0)], false, window, cx);
    });

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             ⋯
             tset(); § no method `tset`"
        }
    );

    editor.update(cx, |editor, cx| {
        editor.unfold_ranges(&[Point::new(0, 0)..Point::new(3, 0)], false, false, cx);
    });

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             function test() { § method `test` defined here (back)
                 return 1
             };

             tset(); § no method `tset`"
        }
    );
}

#[gpui::test]
async fn test_diagnostics_multiple_servers(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "main.js": "
                a();
                b();
                c();
                d();
                e();
            ".unindent()
        }),
    )
    .await;

    let server_id_1 = LanguageServerId(100);
    let server_id_2 = LanguageServerId(101);
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    let editor = diagnostics.update(cx, |diagnostics, _| diagnostics.editor.clone());

    // Two language servers start updating diagnostics
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_started(server_id_1, cx);
        lsp_store.disk_based_diagnostics_started(server_id_2, cx);
        lsp_store
            .update_diagnostics(
                server_id_1,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from("error 1"),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    // The first language server finishes
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_finished(server_id_1, cx);
    });

    // Only the first language server's diagnostics are shown.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.executor().run_until_parked();

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             a(); § error 1
             b();
             c();"
        }
    );

    // The second language server finishes
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                server_id_2,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 1)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("warning 1"),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store.disk_based_diagnostics_finished(server_id_2, cx);
    });

    // Both language server's diagnostics are shown.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.executor().run_until_parked();

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             a(); § error 1
             b(); § warning 1
             c();
             d();"
        }
    );

    // Both language servers start updating diagnostics, and the first server finishes.
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.disk_based_diagnostics_started(server_id_1, cx);
        lsp_store.disk_based_diagnostics_started(server_id_2, cx);
        lsp_store
            .update_diagnostics(
                server_id_1,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(2, 0), lsp::Position::new(2, 1)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from("warning 2"),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store
            .update_diagnostics(
                server_id_2,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap(),
                    diagnostics: vec![],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store.disk_based_diagnostics_finished(server_id_1, cx);
    });

    // Only the first language server's diagnostics are updated.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.executor().run_until_parked();

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             a();
             b(); § warning 1
             c(); § warning 2
             d();
             e();"
        }
    );

    // The second language server finishes.
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                server_id_2,
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/test/main.js")).unwrap(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(3, 0), lsp::Position::new(3, 1)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from("warning 2"),
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store.disk_based_diagnostics_finished(server_id_2, cx);
    });

    // Both language servers' diagnostics are updated.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.executor().run_until_parked();

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
                 § -----
                 a();
                 b();
                 c(); § warning 2
                 d(); § warning 2
                 e();"
        }
    );
}

#[gpui::test(iterations = 20)]
async fn test_random_diagnostics_blocks(cx: &mut TestAppContext, mut rng: StdRng) {
    init_test(cx);

    let operations = env::var("OPERATIONS")
        .map(|i| i.parse().expect("invalid `OPERATIONS` variable"))
        .unwrap_or(10);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;

    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let mutated_diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_center(Box::new(mutated_diagnostics.clone()), window, cx);
    });
    mutated_diagnostics.update_in(cx, |diagnostics, window, _cx| {
        assert!(diagnostics.focus_handle.is_focused(window));
    });

    let mut next_id = 0;
    let mut next_filename = 0;
    let mut language_server_ids = vec![LanguageServerId(0)];
    let mut updated_language_servers = HashSet::default();
    let mut current_diagnostics: HashMap<(PathBuf, LanguageServerId), Vec<lsp::Diagnostic>> =
        Default::default();

    for _ in 0..operations {
        match rng.random_range(0..100) {
            // language server completes its diagnostic check
            0..=20 if !updated_language_servers.is_empty() => {
                let server_id = *updated_language_servers.iter().choose(&mut rng).unwrap();
                log::info!("finishing diagnostic check for language server {server_id}");
                lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store.disk_based_diagnostics_finished(server_id, cx)
                });

                if rng.random_bool(0.5) {
                    cx.run_until_parked();
                }
            }

            // language server updates diagnostics
            _ => {
                let (path, server_id, diagnostics) =
                    match current_diagnostics.iter_mut().choose(&mut rng) {
                        // update existing set of diagnostics
                        Some(((path, server_id), diagnostics)) if rng.random_bool(0.5) => {
                            (path.clone(), *server_id, diagnostics)
                        }

                        // insert a set of diagnostics for a new path
                        _ => {
                            let path: PathBuf =
                                format!(path!("/test/{}.rs"), post_inc(&mut next_filename)).into();
                            let len = rng.random_range(128..256);
                            let content =
                                RandomCharIter::new(&mut rng).take(len).collect::<String>();
                            fs.insert_file(&path, content.into_bytes()).await;

                            let server_id = match language_server_ids.iter().choose(&mut rng) {
                                Some(server_id) if rng.random_bool(0.5) => *server_id,
                                _ => {
                                    let id = LanguageServerId(language_server_ids.len());
                                    language_server_ids.push(id);
                                    id
                                }
                            };

                            (
                                path.clone(),
                                server_id,
                                current_diagnostics.entry((path, server_id)).or_default(),
                            )
                        }
                    };

                updated_language_servers.insert(server_id);

                lsp_store.update(cx, |lsp_store, cx| {
                    log::info!("updating diagnostics. language server {server_id} path {path:?}");
                    randomly_update_diagnostics_for_path(
                        &fs,
                        &path,
                        diagnostics,
                        &mut next_id,
                        &mut rng,
                    );
                    lsp_store
                        .update_diagnostics(
                            server_id,
                            lsp::PublishDiagnosticsParams {
                                uri: lsp::Uri::from_file_path(&path).unwrap_or_else(|_| {
                                    lsp::Uri::from_str("file:///test/fallback.rs").unwrap()
                                }),
                                diagnostics: diagnostics.clone(),
                                version: None,
                            },
                            None,
                            DiagnosticSourceKind::Pushed,
                            &[],
                            cx,
                        )
                        .unwrap()
                });
                cx.executor()
                    .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));

                cx.run_until_parked();
            }
        }
    }

    log::info!("updating mutated diagnostics view");
    mutated_diagnostics.update_in(cx, |diagnostics, window, cx| {
        diagnostics.update_stale_excerpts(window, cx)
    });

    log::info!("constructing reference diagnostics view");
    let reference_diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.run_until_parked();

    let mutated_excerpts =
        editor_content_with_blocks(&mutated_diagnostics.update(cx, |d, _| d.editor.clone()), cx);
    let reference_excerpts = editor_content_with_blocks(
        &reference_diagnostics.update(cx, |d, _| d.editor.clone()),
        cx,
    );

    // The mutated view may contain more than the reference view as
    // we don't currently shrink excerpts when diagnostics were removed.
    let mut ref_iter = reference_excerpts.lines().filter(|line| {
        // ignore $ ---- and $ <file>.rs
        !line.starts_with('§')
            || line.starts_with("§ diagnostic")
            || line.starts_with("§ related info")
    });
    let mut next_ref_line = ref_iter.next();
    let mut skipped_block = false;

    for mut_line in mutated_excerpts.lines() {
        if let Some(ref_line) = next_ref_line {
            if mut_line == ref_line {
                next_ref_line = ref_iter.next();
            } else if mut_line.contains('§')
                // ignore $ ---- and $ <file>.rs
                && (!mut_line.starts_with('§')
                    || mut_line.starts_with("§ diagnostic")
                    || mut_line.starts_with("§ related info"))
            {
                skipped_block = true;
            }
        }
    }

    if next_ref_line.is_some() || skipped_block {
        pretty_assertions::assert_eq!(mutated_excerpts, reference_excerpts);
    }
}

// similar to above, but with inlays. Used to find panics when mixing diagnostics and inlays.
#[gpui::test]
async fn test_random_diagnostics_with_inlays(cx: &mut TestAppContext, mut rng: StdRng) {
    init_test(cx);

    let operations = env::var("OPERATIONS")
        .map(|i| i.parse().expect("invalid `OPERATIONS` variable"))
        .unwrap_or(10);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;

    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let mutated_diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_center(Box::new(mutated_diagnostics.clone()), window, cx);
    });
    mutated_diagnostics.update_in(cx, |diagnostics, window, _cx| {
        assert!(diagnostics.focus_handle.is_focused(window));
    });

    let mut next_id = 0;
    let mut next_filename = 0;
    let mut language_server_ids = vec![LanguageServerId(0)];
    let mut updated_language_servers = HashSet::default();
    let mut current_diagnostics: HashMap<(PathBuf, LanguageServerId), Vec<lsp::Diagnostic>> =
        Default::default();
    let mut next_inlay_id = 0;

    for _ in 0..operations {
        match rng.random_range(0..100) {
            // language server completes its diagnostic check
            0..=20 if !updated_language_servers.is_empty() => {
                let server_id = *updated_language_servers.iter().choose(&mut rng).unwrap();
                log::info!("finishing diagnostic check for language server {server_id}");
                lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store.disk_based_diagnostics_finished(server_id, cx)
                });

                if rng.random_bool(0.5) {
                    cx.run_until_parked();
                }
            }

            21..=50 => mutated_diagnostics.update_in(cx, |diagnostics, window, cx| {
                diagnostics.editor.update(cx, |editor, cx| {
                    let snapshot = editor.snapshot(window, cx);
                    if !snapshot.buffer_snapshot().is_empty() {
                        let position = rng
                            .random_range(MultiBufferOffset(0)..snapshot.buffer_snapshot().len());
                        let position = snapshot.buffer_snapshot().clip_offset(position, Bias::Left);
                        log::info!(
                            "adding inlay at {position}/{}: {:?}",
                            snapshot.buffer_snapshot().len(),
                            snapshot.buffer_snapshot().text(),
                        );

                        editor.splice_inlays(
                            &[],
                            vec![Inlay::edit_prediction(
                                post_inc(&mut next_inlay_id),
                                snapshot.buffer_snapshot().anchor_before(position),
                                Rope::from_iter(["Test inlay ", "next_inlay_id"]),
                            )],
                            cx,
                        );
                    }
                });
            }),

            // language server updates diagnostics
            _ => {
                let (path, server_id, diagnostics) =
                    match current_diagnostics.iter_mut().choose(&mut rng) {
                        // update existing set of diagnostics
                        Some(((path, server_id), diagnostics)) if rng.random_bool(0.5) => {
                            (path.clone(), *server_id, diagnostics)
                        }

                        // insert a set of diagnostics for a new path
                        _ => {
                            let path: PathBuf =
                                format!(path!("/test/{}.rs"), post_inc(&mut next_filename)).into();
                            let len = rng.random_range(128..256);
                            let content =
                                RandomCharIter::new(&mut rng).take(len).collect::<String>();
                            fs.insert_file(&path, content.into_bytes()).await;

                            let server_id = match language_server_ids.iter().choose(&mut rng) {
                                Some(server_id) if rng.random_bool(0.5) => *server_id,
                                _ => {
                                    let id = LanguageServerId(language_server_ids.len());
                                    language_server_ids.push(id);
                                    id
                                }
                            };

                            (
                                path.clone(),
                                server_id,
                                current_diagnostics.entry((path, server_id)).or_default(),
                            )
                        }
                    };

                updated_language_servers.insert(server_id);

                lsp_store.update(cx, |lsp_store, cx| {
                    log::info!("updating diagnostics. language server {server_id} path {path:?}");
                    randomly_update_diagnostics_for_path(
                        &fs,
                        &path,
                        diagnostics,
                        &mut next_id,
                        &mut rng,
                    );
                    lsp_store
                        .update_diagnostics(
                            server_id,
                            lsp::PublishDiagnosticsParams {
                                uri: lsp::Uri::from_file_path(&path).unwrap_or_else(|_| {
                                    lsp::Uri::from_str("file:///test/fallback.rs").unwrap()
                                }),
                                diagnostics: diagnostics.clone(),
                                version: None,
                            },
                            None,
                            DiagnosticSourceKind::Pushed,
                            &[],
                            cx,
                        )
                        .unwrap()
                });
                cx.executor()
                    .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));

                cx.run_until_parked();
            }
        }
    }

    log::info!("updating mutated diagnostics view");
    mutated_diagnostics.update_in(cx, |diagnostics, window, cx| {
        diagnostics.update_stale_excerpts(window, cx)
    });

    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.run_until_parked();
}

#[gpui::test]
async fn active_diagnostics_dismiss_after_invalidation(cx: &mut TestAppContext) {
    init_test(cx);

    let mut cx = EditorTestContext::new(cx).await;
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());

    cx.set_state(indoc! {"
        ˇfn func(abc def: i32) -> u32 {
        }
    "});

    let message = "`Something's wrong!`";
    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostics(
                    LanguageServerId(0),
                    lsp::PublishDiagnosticsParams {
                        uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                        version: None,
                        diagnostics: vec![lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 11),
                                lsp::Position::new(0, 12),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::from(message.to_string()),
                            ..Default::default()
                        }],
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .unwrap()
        });
    });
    cx.run_until_parked();

    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
        assert_eq!(
            editor.active_diagnostic_message(),
            Some(message),
            "Should have a diagnostics group activated"
        );
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostics(
                    LanguageServerId(0),
                    lsp::PublishDiagnosticsParams {
                        uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                        version: None,
                        diagnostics: vec![lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 11),
                                lsp::Position::new(0, 12),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::from(lsp::MarkupContent {
                                kind: lsp::MarkupKind::Markdown,
                                value: message.to_string(),
                            }),
                            ..Default::default()
                        }],
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .unwrap()
        });
    });
    cx.run_until_parked();
    cx.update_editor(|editor, _, _| {
        assert_eq!(
            editor.active_diagnostic_message(),
            None,
            "changing only the diagnostic's Markdown rendering should invalidate the active group"
        );
    });

    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
        assert_eq!(editor.active_diagnostic_message(), Some(message));
    });

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostics(
                    LanguageServerId(0),
                    lsp::PublishDiagnosticsParams {
                        uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                        version: None,
                        diagnostics: Vec::new(),
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .unwrap()
        });
    });
    cx.run_until_parked();
    cx.update_editor(|editor, _, _| {
        assert_eq!(editor.active_diagnostic_message(), None);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});

    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
        assert_eq!(editor.active_diagnostic_message(), None);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});
}

#[gpui::test]
async fn cycle_through_same_place_diagnostics(cx: &mut TestAppContext) {
    init_test(cx);

    let mut cx = EditorTestContext::new(cx).await;
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());

    cx.set_state(indoc! {"
        ˇfn func(abc def: i32) -> u32 {
        }
    "});

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostics(
                    LanguageServerId(0),
                    lsp::PublishDiagnosticsParams {
                        uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                        version: None,
                        diagnostics: vec![
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 11),
                                    lsp::Position::new(0, 12),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 12),
                                    lsp::Position::new(0, 15),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 12),
                                    lsp::Position::new(0, 15),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 25),
                                    lsp::Position::new(0, 28),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                ..Default::default()
                            },
                        ],
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .unwrap()
        });
    });
    cx.run_until_parked();

    //// Backward

    // Fourth diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_prev_diagnostic(&GoToPreviousDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc def: i32) -> ˇu32 {
        }
    "});

    // Third diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_prev_diagnostic(&GoToPreviousDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc ˇdef: i32) -> u32 {
        }
    "});

    // Second diagnostic, same place
    cx.update_editor(|editor, window, cx| {
        editor.go_to_prev_diagnostic(&GoToPreviousDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc ˇdef: i32) -> u32 {
        }
    "});

    // First diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_prev_diagnostic(&GoToPreviousDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});

    // Wrapped over, fourth diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_prev_diagnostic(&GoToPreviousDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc def: i32) -> ˇu32 {
        }
    "});

    cx.update_editor(|editor, window, cx| {
        editor.move_to_beginning(&MoveToBeginning, window, cx);
    });
    cx.assert_editor_state(indoc! {"
        ˇfn func(abc def: i32) -> u32 {
        }
    "});

    //// Forward

    // First diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});

    // Second diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc ˇdef: i32) -> u32 {
        }
    "});

    // Third diagnostic, same place
    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc ˇdef: i32) -> u32 {
        }
    "});

    // Fourth diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abc def: i32) -> ˇu32 {
        }
    "});

    // Wrapped around, first diagnostic
    cx.update_editor(|editor, window, cx| {
        editor.go_to_diagnostic(&GoToDiagnostic::default(), window, cx);
    });
    cx.assert_editor_state(indoc! {"
        fn func(abcˇ def: i32) -> u32 {
        }
    "});
}

#[gpui::test]
async fn test_diagnostics_with_links(cx: &mut TestAppContext) {
    init_test(cx);

    let mut cx = EditorTestContext::new(cx).await;

    cx.set_state(indoc! {"
        fn func(abˇc def: i32) -> u32 {
        }
    "});
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 8), lsp::Position::new(0, 12)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from(
                            "we've had problems with <https://link.one>, and <https://link.two> is broken",
                        ),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
    }).unwrap();
    cx.run_until_parked();
    cx.update_editor(|editor, window, cx| {
        editor::hover_popover::hover(editor, &Default::default(), window, cx)
    });
    cx.run_until_parked();
    cx.update_editor(|editor, _, _| assert!(editor.hover_state.diagnostic_popover.is_some()))
}

#[gpui::test]
fn test_nearby_related_diagnostic_links_back_to_primary(cx: &mut TestAppContext) {
    init_test(cx);

    let buffer_id = BufferId::new(1).expect("test buffer ID should be nonzero");
    let group_id = 1;
    let diagnostic_group = [
        DiagnosticEntryRef {
            range: text::Point::new(10, 4)..text::Point::new(10, 16),
            diagnostic: &Diagnostic {
                message: "the trait bound `(): HasTest` is not satisfied".into(),
                is_primary: true,
                group_id,
                ..Default::default()
            },
        },
        DiagnosticEntryRef {
            range: text::Point::new(13, 0)..text::Point::new(13, 22),
            diagnostic: &Diagnostic {
                message: "required by a bound in `Test::TestAssoc`".into(),
                group_id,
                ..Default::default()
            },
        },
    ];

    let primary_index = diagnostic_group
        .iter()
        .position(|entry| entry.diagnostic.is_primary)
        .expect("test diagnostic group should contain a primary diagnostic");
    let expected_back_link =
        format!("([back](file://#diagnostic-{buffer_id}-{group_id}-{primary_index}))");

    cx.update(|cx| {
        let blocks = diagnostic_renderer::DiagnosticRenderer::diagnostic_blocks_for_group(
            diagnostic_group.to_vec(),
            buffer_id,
            None,
            None,
            cx,
        );

        let [_primary_block, related_block] = blocks.as_slice() else {
            panic!("expected one primary and one related diagnostic block");
        };

        let markdown = related_block.markdown.read(cx).source();

        assert!(
            markdown.contains(&expected_back_link),
            "related diagnostic should link back to the primary diagnostic, got: {}",
            markdown
        );
    });
}

#[gpui::test]
async fn test_markup_content_diagnostic_messages_render_as_markdown(cx: &mut TestAppContext) {
    init_test(cx);

    let mut cx = EditorTestContext::new(cx).await;

    cx.set_state(indoc! {"
        fn func(abˇc def: i32) -> u32 {
        }
    "});
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                    version: None,
                    diagnostics: vec![
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 8),
                                lsp::Position::new(0, 12),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                                kind: lsp::MarkupKind::Markdown,
                                value: "`abc` is **not** defined".to_string(),
                            }),
                            ..Default::default()
                        },
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 17),
                                lsp::Position::new(0, 20),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::from("`i32` is **not** a type"),
                            ..Default::default()
                        },
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 21),
                                lsp::Position::new(0, 24),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            source: Some("rustc".to_string()),
                            code: Some(lsp::NumberOrString::String("E0425".to_string())),
                            message: lsp::DiagnosticMessage::from(lsp::MarkupContent {
                                kind: lsp::MarkupKind::Markdown,
                                value: "```rust\nlet x = unknown;\n```".to_string(),
                            }),
                            ..Default::default()
                        },
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 25),
                                lsp::Position::new(0, 28),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                                kind: lsp::MarkupKind::PlainText,
                                value: "`u32` is **not** a type".to_string(),
                            }),
                            ..Default::default()
                        },
                    ],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_editor(|editor, window, cx| {
        editor::hover_popover::hover(editor, &Default::default(), window, cx)
    });
    cx.run_until_parked();
    cx.update_editor(|editor, _, _| assert!(editor.hover_state.diagnostic_popover.is_some()));

    let buffer_id = cx.update_buffer(|buffer, _| buffer.remote_id());
    cx.update_editor(|editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);

        // Markdown MarkupContent is rendered as the markdown the server sent,
        // while PlainText MarkupContent and plain string messages are escaped.
        let group = snapshot
            .buffer_snapshot()
            .diagnostic_group(buffer_id, 0)
            .collect::<Vec<_>>();
        let blocks = diagnostic_renderer::DiagnosticRenderer::diagnostic_blocks_for_group(
            group, buffer_id, None, None, cx,
        );
        assert_eq!(
            blocks[0].markdown.read(cx).source(),
            "`abc` is **not** defined"
        );

        let group = snapshot
            .buffer_snapshot()
            .diagnostic_group(buffer_id, 1)
            .collect::<Vec<_>>();
        let blocks = diagnostic_renderer::DiagnosticRenderer::diagnostic_blocks_for_group(
            group, buffer_id, None, None, cx,
        );
        assert_eq!(
            blocks[0].markdown.read(cx).source(),
            markdown::Markdown::escape("`i32` is **not** a type").as_ref(),
        );

        let group = snapshot
            .buffer_snapshot()
            .diagnostic_group(buffer_id, 2)
            .collect::<Vec<_>>();
        let blocks = diagnostic_renderer::DiagnosticRenderer::diagnostic_blocks_for_group(
            group, buffer_id, None, None, cx,
        );
        assert_eq!(
            blocks[0].markdown.read(cx).source(),
            "```rust\nlet x = unknown;\n```\n\n(rustc E0425)"
        );

        let group = snapshot
            .buffer_snapshot()
            .diagnostic_group(buffer_id, 3)
            .collect::<Vec<_>>();
        let blocks = diagnostic_renderer::DiagnosticRenderer::diagnostic_blocks_for_group(
            group, buffer_id, None, None, cx,
        );
        assert_eq!(
            blocks[0].markdown.read(cx).source(),
            markdown::Markdown::escape("`u32` is **not** a type").as_ref(),
        );
    });
}

#[gpui::test]
async fn test_diagnostics_views_update_when_only_markdown_changes(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({ "main.rs": "x\n" }))
        .await;

    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .unwrap();
    let project_path = project::ProjectPath {
        worktree_id: project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        }),
        path: rel_path("main.rs").into(),
    };
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(project_path.clone(), cx)
        })
        .await
        .unwrap();
    let uri = lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap();
    let language_server_id = LanguageServerId(0);

    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                language_server_id,
                lsp::PublishDiagnosticsParams {
                    uri: uri.clone(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("`x`"),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
        .unwrap();

    let project_diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    let project_editor =
        project_diagnostics.update(cx, |diagnostics, _| diagnostics.editor.clone());
    let buffer_diagnostics = window.build_entity(cx, |window, cx| {
        BufferDiagnosticsEditor::new(
            project_path,
            project.clone(),
            Some(buffer),
            true,
            window,
            cx,
        )
    });
    let buffer_editor =
        buffer_diagnostics.update(cx, |diagnostics, _| diagnostics.editor().clone());

    project_diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.run_until_parked();

    let expected_content = indoc! {"
        § main.rs
        § -----
        x § `x`"};
    assert_eq!(
        editor_content_with_blocks(&project_editor, cx),
        expected_content
    );
    assert_eq!(
        editor_content_with_blocks(&buffer_editor, cx),
        expected_content
    );

    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                language_server_id,
                lsp::PublishDiagnosticsParams {
                    uri,
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from(lsp::MarkupContent {
                            kind: lsp::MarkupKind::Markdown,
                            value: "`x`".to_string(),
                        }),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
        .unwrap();

    project_diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));
    cx.run_until_parked();

    let expected_content = indoc! {"
        § main.rs
        § -----
        x § x"};
    assert_eq!(
        editor_content_with_blocks(&project_editor, cx),
        expected_content
    );
    assert_eq!(
        editor_content_with_blocks(&buffer_editor, cx),
        expected_content
    );
}

#[gpui::test]
async fn test_hover_diagnostic_and_info_popovers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
            ..Default::default()
        },
        cx,
    )
    .await;

    // Hover with just diagnostic, pops DiagnosticPopover immediately and then
    // info popover once request completes
    cx.set_state(indoc! {"
        fn teˇst() { println!(); }
    "});
    // Send diagnostic to client
    let range = cx.lsp_range(indoc! {"
        fn «test»() { println!(); }
    "});
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());
    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path(path!("/root/dir/file.rs")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range,
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("A test diagnostic message."),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
    })
    .unwrap();
    cx.run_until_parked();

    // Hover pops diagnostic immediately
    cx.update_editor(|editor, window, cx| editor::hover_popover::hover(editor, &Hover, window, cx));
    cx.background_executor.run_until_parked();

    cx.editor(|Editor { hover_state, .. }, _, _| {
        assert!(hover_state.diagnostic_popover.is_some());
        assert!(hover_state.info_popovers.is_empty());
    });

    // Info Popover shows after request responded to
    let range = cx.lsp_range(indoc! {"
            fn «test»() { println!(); }
        "});
    cx.set_request_handler::<lsp::request::HoverRequest, _, _>(move |_, _, _| async move {
        Ok(Some(lsp::Hover {
            contents: lsp::HoverContents::Markup(lsp::MarkupContent {
                kind: lsp::MarkupKind::Markdown,
                value: "some new docs".to_string(),
            }),
            range: Some(range),
        }))
    });
    let delay = cx.update(|_, cx| EditorSettings::get_global(cx).hover_popover_delay.0 + 1);
    cx.background_executor
        .advance_clock(Duration::from_millis(delay));

    cx.background_executor.run_until_parked();
    cx.editor(|Editor { hover_state, .. }, _, _| {
        hover_state.diagnostic_popover.is_some() && hover_state.info_task.is_some()
    });
}
#[gpui::test]
async fn test_diagnostics_with_code(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "main.js": "
                function test() {
                    const x = 10;
                    const y = 20;
                    return 1;
                }
                test();
            "
            .unindent(),
        }),
    )
    .await;

    let language_server_id = LanguageServerId(0);
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let uri = lsp::Uri::from_file_path(path!("/root/main.js")).unwrap();

    // Create diagnostics with code fields
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                language_server_id,
                lsp::PublishDiagnosticsParams {
                    uri: uri.clone(),
                    diagnostics: vec![
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(1, 4),
                                lsp::Position::new(1, 14),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::WARNING),
                            code: Some(lsp::NumberOrString::String("no-unused-vars".to_string())),
                            source: Some("eslint".to_string()),
                            message: lsp::DiagnosticMessage::from(
                                "'x' is assigned a value but never used",
                            ),
                            ..Default::default()
                        },
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(2, 4),
                                lsp::Position::new(2, 14),
                            ),
                            severity: Some(lsp::DiagnosticSeverity::WARNING),
                            code: Some(lsp::NumberOrString::String("no-unused-vars".to_string())),
                            source: Some("eslint".to_string()),
                            message: lsp::DiagnosticMessage::from(
                                "'y' is assigned a value but never used",
                            ),
                            ..Default::default()
                        },
                    ],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    // Open the project diagnostics view
    let diagnostics = window.build_entity(cx, |window, cx| {
        ProjectDiagnosticsEditor::new(true, project.clone(), workspace.downgrade(), window, cx)
    });
    let editor = diagnostics.update(cx, |diagnostics, _| diagnostics.editor.clone());

    diagnostics
        .next_notification(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10), cx)
        .await;

    // Verify that the diagnostic codes are displayed correctly
    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.js
             § -----
             function test() {
                 const x = 10; § 'x' is assigned a value but never used (eslint no-unused-vars)
                 const y = 20; § 'y' is assigned a value but never used (eslint no-unused-vars)
                 return 1;
             }"
        }
    );
}

#[gpui::test]
async fn go_to_diagnostic_with_severity(cx: &mut TestAppContext) {
    init_test(cx);

    let mut cx = EditorTestContext::new(cx).await;
    let lsp_store =
        cx.update_editor(|editor, _, cx| editor.project().unwrap().read(cx).lsp_store());

    cx.set_state(indoc! {"error warning info hiˇnt"});

    cx.update(|_, cx| {
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostics(
                    LanguageServerId(0),
                    lsp::PublishDiagnosticsParams {
                        uri: lsp::Uri::from_file_path(path!("/root/file")).unwrap(),
                        version: None,
                        diagnostics: vec![
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 5),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 6),
                                    lsp::Position::new(0, 13),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::WARNING),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 14),
                                    lsp::Position::new(0, 18),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::INFORMATION),
                                ..Default::default()
                            },
                            lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 19),
                                    lsp::Position::new(0, 23),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::HINT),
                                ..Default::default()
                            },
                        ],
                    },
                    None,
                    DiagnosticSourceKind::Pushed,
                    &[],
                    cx,
                )
                .unwrap()
        });
    });
    cx.run_until_parked();

    macro_rules! go {
        ($severity:expr) => {
            cx.update_editor(|editor, window, cx| {
                editor.go_to_diagnostic(
                    &GoToDiagnostic {
                        severity: $severity,
                    },
                    window,
                    cx,
                );
            });
        };
    }

    // Default, should cycle through all diagnostics
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"error warning info ˇhint"});
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"ˇerror warning info hint"});
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"error ˇwarning info hint"});
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"error warning ˇinfo hint"});
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"error warning info ˇhint"});
    go!(GoToDiagnosticSeverityFilter::default());
    cx.assert_editor_state(indoc! {"ˇerror warning info hint"});

    let only_info = GoToDiagnosticSeverityFilter::Only(GoToDiagnosticSeverity::Information);
    go!(only_info);
    cx.assert_editor_state(indoc! {"error warning ˇinfo hint"});
    go!(only_info);
    cx.assert_editor_state(indoc! {"error warning ˇinfo hint"});

    let no_hints = GoToDiagnosticSeverityFilter::Range {
        min: GoToDiagnosticSeverity::Information,
        max: GoToDiagnosticSeverity::Error,
    };

    go!(no_hints);
    cx.assert_editor_state(indoc! {"ˇerror warning info hint"});
    go!(no_hints);
    cx.assert_editor_state(indoc! {"error ˇwarning info hint"});
    go!(no_hints);
    cx.assert_editor_state(indoc! {"error warning ˇinfo hint"});
    go!(no_hints);
    cx.assert_editor_state(indoc! {"ˇerror warning info hint"});

    let warning_info = GoToDiagnosticSeverityFilter::Range {
        min: GoToDiagnosticSeverity::Information,
        max: GoToDiagnosticSeverity::Warning,
    };

    go!(warning_info);
    cx.assert_editor_state(indoc! {"error ˇwarning info hint"});
    go!(warning_info);
    cx.assert_editor_state(indoc! {"error warning ˇinfo hint"});
    go!(warning_info);
    cx.assert_editor_state(indoc! {"error ˇwarning info hint"});
}

#[gpui::test]
async fn test_buffer_diagnostics(cx: &mut TestAppContext) {
    init_test(cx);

    // We'll be creating two different files, both with diagnostics, so we can
    // later verify that, since the `BufferDiagnosticsEditor` only shows
    // diagnostics for the provided path, the diagnostics for the other file
    // will not be shown, contrary to what happens with
    // `ProjectDiagnosticsEditor`.
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "main.rs": "
                fn main() {
                    let x = vec![];
                    let y = vec![];
                    a(x);
                    b(y);
                    c(y);
                    d(x);
                }
            "
            .unindent(),
            "other.rs": "
                fn other() {
                    let unused = 42;
                    undefined_function();
                }
            "
            .unindent(),
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let project_path = project::ProjectPath {
        worktree_id: project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        }),
        path: rel_path("main.rs").into(),
    };
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(project_path.clone(), cx)
        })
        .await
        .ok();

    // Create the diagnostics for `main.rs`.
    let language_server_id = LanguageServerId(0);
    let uri = lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.update_diagnostics(language_server_id, lsp::PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: vec![
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(5, 6), lsp::Position::new(5, 7)),
                    severity: Some(lsp::DiagnosticSeverity::WARNING),
                    message: lsp::DiagnosticMessage::from(
                        "use of moved value\nvalue used here after move",
                    ),
                    related_information: Some(vec![
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(2, 8), lsp::Position::new(2, 9))),
                            message: "move occurs because `y` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                        },
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(4, 6), lsp::Position::new(4, 7))),
                            message: "value moved here".to_string()
                        },
                    ]),
                    ..Default::default()
                },
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(6, 6), lsp::Position::new(6, 7)),
                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                    message: lsp::DiagnosticMessage::from(
                        "use of moved value\nvalue used here after move",
                    ),
                    related_information: Some(vec![
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9))),
                            message: "move occurs because `x` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                        },
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(3, 6), lsp::Position::new(3, 7))),
                            message: "value moved here".to_string()
                        },
                    ]),
                    ..Default::default()
                }
            ],
            version: None
        }, None, DiagnosticSourceKind::Pushed, &[], cx).unwrap();

        // Create diagnostics for other.rs to ensure that the file and
        // diagnostics are not included in `BufferDiagnosticsEditor` when it is
        // deployed for main.rs.
        lsp_store.update_diagnostics(language_server_id, lsp::PublishDiagnosticsParams {
            uri: lsp::Uri::from_file_path(path!("/test/other.rs")).unwrap(),
            diagnostics: vec![
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 14)),
                    severity: Some(lsp::DiagnosticSeverity::WARNING),
                    message: lsp::DiagnosticMessage::from("unused variable: `unused`"),
                    ..Default::default()
                },
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(2, 4), lsp::Position::new(2, 22)),
                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                    message: lsp::DiagnosticMessage::from(
                        "cannot find function `undefined_function` in this scope",
                    ),
                    ..Default::default()
                }
            ],
            version: None
        }, None, DiagnosticSourceKind::Pushed, &[], cx).unwrap();
    });

    let buffer_diagnostics = window.build_entity(cx, |window, cx| {
        BufferDiagnosticsEditor::new(
            project_path.clone(),
            project.clone(),
            buffer,
            true,
            window,
            cx,
        )
    });
    let editor = buffer_diagnostics.update(cx, |buffer_diagnostics, _| {
        buffer_diagnostics.editor().clone()
    });

    // Since the excerpt updates is handled by a background task, we need to
    // wait a little bit to ensure that the buffer diagnostic's editor content
    // is rendered.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.rs
             § -----
             fn main() {
                 let x = vec![];
             § move occurs because `x` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 let y = vec![];
             § move occurs because `y` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 a(x); § value moved here (back)
                 b(y); § value moved here (back)
                 c(y);
             § use of moved value
             § value used here after move
                 d(x);
             § use of moved value
             § value used here after move
             § hint: move occurs because `x` has type `Vec<char>`, which does not
             § implement the `Copy` trait
             }"
        }
    );
}

#[gpui::test]
async fn test_buffer_diagnostics_without_warnings(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "main.rs": "
                fn main() {
                    let x = vec![];
                    let y = vec![];
                    a(x);
                    b(y);
                    c(y);
                    d(x);
                }
            "
            .unindent(),
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let project_path = project::ProjectPath {
        worktree_id: project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        }),
        path: rel_path("main.rs").into(),
    };
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(project_path.clone(), cx)
        })
        .await
        .ok();

    let language_server_id = LanguageServerId(0);
    let uri = lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.update_diagnostics(language_server_id, lsp::PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: vec![
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(5, 6), lsp::Position::new(5, 7)),
                    severity: Some(lsp::DiagnosticSeverity::WARNING),
                    message: lsp::DiagnosticMessage::from(
                        "use of moved value\nvalue used here after move",
                    ),
                    related_information: Some(vec![
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(2, 8), lsp::Position::new(2, 9))),
                            message: "move occurs because `y` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                        },
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(4, 6), lsp::Position::new(4, 7))),
                            message: "value moved here".to_string()
                        },
                    ]),
                    ..Default::default()
                },
                lsp::Diagnostic{
                    range: lsp::Range::new(lsp::Position::new(6, 6), lsp::Position::new(6, 7)),
                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                    message: lsp::DiagnosticMessage::from(
                        "use of moved value\nvalue used here after move",
                    ),
                    related_information: Some(vec![
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9))),
                            message: "move occurs because `x` has type `Vec<char>`, which does not implement the `Copy` trait".to_string()
                        },
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(uri.clone(), lsp::Range::new(lsp::Position::new(3, 6), lsp::Position::new(3, 7))),
                            message: "value moved here".to_string()
                        },
                    ]),
                    ..Default::default()
                }
            ],
            version: None
        }, None, DiagnosticSourceKind::Pushed, &[], cx).unwrap();
    });

    let include_warnings = false;
    let buffer_diagnostics = window.build_entity(cx, |window, cx| {
        BufferDiagnosticsEditor::new(
            project_path.clone(),
            project.clone(),
            buffer,
            include_warnings,
            window,
            cx,
        )
    });

    let editor = buffer_diagnostics.update(cx, |buffer_diagnostics, _cx| {
        buffer_diagnostics.editor().clone()
    });

    // Since the excerpt updates is handled by a background task, we need to
    // wait a little bit to ensure that the buffer diagnostic's editor content
    // is rendered.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.rs
             § -----
             fn main() {
                 let x = vec![];
             § move occurs because `x` has type `Vec<char>`, which does not implement
             § the `Copy` trait (back)
                 let y = vec![];
                 a(x); § value moved here (back)
                 b(y);
                 c(y);
                 d(x);
             § use of moved value
             § value used here after move
             § hint: move occurs because `x` has type `Vec<char>`, which does not
             § implement the `Copy` trait
             }"
        }
    );
}

#[gpui::test]
async fn test_buffer_diagnostics_multiple_servers(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "main.rs": "
                fn main() {
                    let x = vec![];
                    let y = vec![];
                    a(x);
                    b(y);
                    c(y);
                    d(x);
                }
            "
            .unindent(),
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let project_path = project::ProjectPath {
        worktree_id: project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        }),
        path: rel_path("main.rs").into(),
    };
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(project_path.clone(), cx)
        })
        .await
        .ok();

    // Create the diagnostics for `main.rs`.
    // Two warnings are being created, one for each language server, in order to
    // assert that both warnings are rendered in the editor.
    let language_server_id_a = LanguageServerId(0);
    let language_server_id_b = LanguageServerId(1);
    let uri = lsp::Uri::from_file_path(path!("/test/main.rs")).unwrap();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                language_server_id_a,
                lsp::PublishDiagnosticsParams {
                    uri: uri.clone(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(5, 6), lsp::Position::new(5, 7)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from(
                            "use of moved value\nvalue used here after move",
                        ),
                        related_information: None,
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();

        lsp_store
            .update_diagnostics(
                language_server_id_b,
                lsp::PublishDiagnosticsParams {
                    uri: uri.clone(),
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(6, 6), lsp::Position::new(6, 7)),
                        severity: Some(lsp::DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from(
                            "use of moved value\nvalue used here after move",
                        ),
                        related_information: None,
                        ..Default::default()
                    }],
                    version: None,
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    let buffer_diagnostics = window.build_entity(cx, |window, cx| {
        BufferDiagnosticsEditor::new(
            project_path.clone(),
            project.clone(),
            buffer,
            true,
            window,
            cx,
        )
    });
    let editor = buffer_diagnostics.update(cx, |buffer_diagnostics, _| {
        buffer_diagnostics.editor().clone()
    });

    // Since the excerpt updates is handled by a background task, we need to
    // wait a little bit to ensure that the buffer diagnostic's editor content
    // is rendered.
    cx.executor()
        .advance_clock(DIAGNOSTICS_UPDATE_DEBOUNCE + Duration::from_millis(10));

    pretty_assertions::assert_eq!(
        editor_content_with_blocks(&editor, cx),
        indoc::indoc! {
            "§ main.rs
             § -----
                 a(x);
                 b(y);
                 c(y);
             § use of moved value
             § value used here after move
                 d(x);
             § use of moved value
             § value used here after move
             }"
        }
    );

    buffer_diagnostics.update(cx, |buffer_diagnostics, _cx| {
        assert_eq!(
            *buffer_diagnostics.summary(),
            DiagnosticSummary {
                warning_count: 2,
                error_count: 0
            }
        );
    })
}

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        zlog::init_test();
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        crate::init(cx);
        editor::init(cx);
    });
}

fn randomly_update_diagnostics_for_path(
    fs: &FakeFs,
    path: &Path,
    diagnostics: &mut Vec<lsp::Diagnostic>,
    next_id: &mut usize,
    rng: &mut impl Rng,
) {
    let mutation_count = rng.random_range(1..=3);
    for _ in 0..mutation_count {
        if rng.random_bool(0.3) && !diagnostics.is_empty() {
            let idx = rng.random_range(0..diagnostics.len());
            log::info!("  removing diagnostic at index {idx}");
            diagnostics.remove(idx);
        } else {
            let unique_id = *next_id;
            *next_id += 1;

            let new_diagnostic = random_lsp_diagnostic(rng, fs, path, unique_id);

            let ix = rng.random_range(0..=diagnostics.len());
            log::info!(
                "  inserting {} at index {ix}. {},{}..{},{}",
                new_diagnostic.message,
                new_diagnostic.range.start.line,
                new_diagnostic.range.start.character,
                new_diagnostic.range.end.line,
                new_diagnostic.range.end.character,
            );
            for related in new_diagnostic.related_information.iter().flatten() {
                log::info!(
                    "   {}. {},{}..{},{}",
                    related.message,
                    related.location.range.start.line,
                    related.location.range.start.character,
                    related.location.range.end.line,
                    related.location.range.end.character,
                );
            }
            diagnostics.insert(ix, new_diagnostic);
        }
    }
}

fn random_lsp_diagnostic(
    rng: &mut impl Rng,
    fs: &FakeFs,
    path: &Path,
    unique_id: usize,
) -> lsp::Diagnostic {
    // Intentionally allow erroneous ranges some of the time (that run off the end of the file),
    // because language servers can potentially give us those, and we should handle them gracefully.
    const ERROR_MARGIN: usize = 10;

    let file_content = fs.read_file_sync(path).unwrap();
    let file_text = Rope::from(String::from_utf8_lossy(&file_content).as_ref());

    let start = rng.random_range(0..file_text.len().saturating_add(ERROR_MARGIN));
    let end = rng.random_range(start..file_text.len().saturating_add(ERROR_MARGIN));

    let start_point = file_text.offset_to_point_utf16(start);
    let end_point = file_text.offset_to_point_utf16(end);

    let range = lsp::Range::new(
        lsp::Position::new(start_point.row, start_point.column),
        lsp::Position::new(end_point.row, end_point.column),
    );

    let severity = if rng.random_bool(0.5) {
        Some(lsp::DiagnosticSeverity::ERROR)
    } else {
        Some(lsp::DiagnosticSeverity::WARNING)
    };

    let message = format!("diagnostic {unique_id}");

    let related_information = if rng.random_bool(0.3) {
        let info_count = rng.random_range(1..=3);
        let mut related_info = Vec::with_capacity(info_count);

        for i in 0..info_count {
            let info_start = rng.random_range(0..file_text.len().saturating_add(ERROR_MARGIN));
            let info_end =
                rng.random_range(info_start..file_text.len().saturating_add(ERROR_MARGIN));

            let info_start_point = file_text.offset_to_point_utf16(info_start);
            let info_end_point = file_text.offset_to_point_utf16(info_end);

            let info_range = lsp::Range::new(
                lsp::Position::new(info_start_point.row, info_start_point.column),
                lsp::Position::new(info_end_point.row, info_end_point.column),
            );

            related_info.push(lsp::DiagnosticRelatedInformation {
                location: lsp::Location::new(lsp::Uri::from_file_path(path).unwrap(), info_range),
                message: format!("related info {i} for diagnostic {unique_id}"),
            });
        }

        Some(related_info)
    } else {
        None
    };

    lsp::Diagnostic {
        range,
        severity,
        message: lsp::DiagnosticMessage::from(message),
        related_information,
        data: None,
        ..Default::default()
    }
}
