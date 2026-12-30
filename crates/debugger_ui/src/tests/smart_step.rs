#![expect(clippy::result_large_err)]

use super::{active_debug_session_panel, init_test, init_test_workspace, start_debug_session};
use crate::{SmartStepInto, StepInto, session::running::RunningState};
use dap::{
    client::DebugAdapterClient,
    requests::{Initialize, Scopes, StackTrace, StepIn, StepInTargets, Threads},
};
use editor::{Editor, HighlightKey, NavigationOverlayKey};
use gpui::{Entity, Focusable, KeyBinding, TestAppContext, VisualTestContext};
use project::{
    FakeFs, Project,
    debugger::session::{StepInSelection, ThreadId, ThreadStatus},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use util::path;
use workspace::{Workspace, notifications::NotificationId};

struct Paused {
    workspace: Entity<Workspace>,
    running: Entity<RunningState>,
    client: Arc<DebugAdapterClient>,
    visual: VisualTestContext,
}

fn stopped() -> dap::messages::Events {
    dap::messages::Events::Stopped(dap::StoppedEvent {
        reason: dap::StoppedEventReason::Breakpoint,
        description: None,
        thread_id: Some(3),
        preserve_focus_hint: None,
        text: None,
        all_threads_stopped: Some(true),
        hit_breakpoint_ids: None,
    })
}

async fn paused(cx: &mut TestAppContext, supports_targets: bool) -> Paused {
    init_test(cx);
    cx.update(|cx| {
        cx.bind_keys([
            KeyBinding::new("f7", StepInto, None),
            KeyBinding::new("shift-f7", SmartStepInto, None),
            KeyBinding::new("down", menu::SelectNext, Some("menu")),
            KeyBinding::new("enter", menu::Confirm, Some("menu")),
            KeyBinding::new("escape", menu::Cancel, Some("menu")),
        ])
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({"Main.java":"join(load(), load());\njoin(\"😀\", load());"}),
    )
    .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let window = init_test_workspace(&project, cx).await;
    let mut visual = VisualTestContext::from_window(*window, cx);
    let cx = &mut visual;
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let session = start_debug_session(&window, cx, move |client| {
        client.on_request::<Initialize, _>(move |_, _| {
            Ok(dap::Capabilities {
                supports_step_in_targets_request: Some(supports_targets),
                ..Default::default()
            })
        });
    })
    .expect("session");
    let client = session.read_with(cx, |session, _| session.adapter_client().expect("adapter"));
    client.on_request::<Threads, _>(|_, _| {
        Ok(dap::ThreadsResponse {
            threads: vec![dap::Thread {
                id: 3,
                name: "main".into(),
            }],
        })
    });
    client.on_request::<Scopes, _>(|_, _| Ok(dap::ScopesResponse { scopes: Vec::new() }));
    client.on_request::<StackTrace, _>(|_, _| {
        Ok(serde_json::from_value(json!({
            "stackFrames": [
                {"id":44, "name":"main", "source":{"path":path!("/project/Main.java")}, "line":1, "column":1},
                {"id":57, "name":"caller", "source":{"path":path!("/project/Main.java")}, "line":2, "column":1}
            ], "totalFrames":2
        })).expect("stack"))
    });
    let running = active_debug_session_panel(window, cx)
        .read_with(cx, |item, _| item.running_state().clone());
    client.fake_event(stopped()).await;
    cx.run_until_parked();
    session.update(cx, |session, cx| session.threads(cx));
    cx.run_until_parked();
    let frames = running.read_with(cx, |state, _| state.stack_frame_list().clone());
    for _ in 0..2 {
        frames.update_in(cx, |frames, window, cx| {
            frames.build_entries(true, window, cx)
        });
        cx.run_until_parked();
    }
    assert_eq!(
        running.read_with(cx, |state, cx| state.selected_stack_frame_id(cx)),
        Some(44)
    );
    Paused {
        workspace,
        running,
        client,
        visual,
    }
}

fn has_step_feedback(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
    workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&NotificationId::unique::<StepInSelection>())
    })
}

fn duplicate_calls(client: &DebugAdapterClient) {
    client.on_request::<StepInTargets, _>(|_, args| {
        assert_eq!(args.frame_id, 44);
        Ok(serde_json::from_value(json!({"targets":[
            {"id":91, "label":"load()", "line":1, "column":14, "endColumn":18},
            {"id":12, "label":"load()", "line":1, "column":6, "endLine":1, "endColumn":10},
            {"id":3, "label":"read()"},
            {"id":29, "label":"read()"}
        ]}))
        .expect("step targets"))
    });
}

const STEP_HIGHLIGHT: HighlightKey =
    HighlightKey::NavigationOverlay(NavigationOverlayKey::unique::<StepInSelection>());

fn assert_preview(
    editor: &Entity<Editor>,
    columns: Option<std::ops::Range<u32>>,
    cx: &mut VisualTestContext,
) {
    editor.update_in(cx, |editor, window, cx| {
        assert_eq!(
            editor.has_background_highlights(STEP_HIGHLIGHT),
            columns.is_some()
        );
        if let Some(columns) = columns {
            assert!(
                editor
                    .all_text_background_highlights(window, cx)
                    .iter()
                    .any(|(range, _)| {
                        range.start.column() == columns.start && range.end.column() == columns.end
                    })
            );
        }
    });
}

#[gpui::test]
async fn smart_step_unsupported_reports_without_stepping(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, false).await;
    let cx = &mut visual;
    client.on_request::<StepInTargets, _>(|_, _| panic!("no target capability"));
    client.on_request::<StepIn, _>(|_, _| panic!("unexpected fallback to stepIn"));
    cx.simulate_keystrokes("shift-f7");
    assert!(has_step_feedback(&workspace, cx));
    assert_eq!(
        running.read_with(cx, |running, cx| running.thread_status(cx)),
        Some(ThreadStatus::Stopped)
    );
}

#[gpui::test]
async fn smart_step_empty_failed_and_ambiguous_targets_allow_a_retry(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    let mut request = 0;
    client.on_request::<StepInTargets, _>(move |_, args| {
        assert_eq!(args.frame_id, 44);
        request += 1;
        match request {
            1 => Ok(dap::StepInTargetsResponse {
                targets: Vec::new(),
            }),
            2 => Err(dap::ErrorResponse { error: None }),
            3 => Ok(serde_json::from_value(json!({"targets":[
                {"id":17,"label":"load()"}, {"id":17,"label":"join()"}
            ]}))
            .expect("duplicate IDs")),
            _ => Ok(
                serde_json::from_value(json!({"targets":[{"id":0,"label":"load()"}]}))
                    .expect("target zero"),
            ),
        }
    });
    let steps = Arc::new(AtomicUsize::new(0));
    client.on_request::<StepIn, _>({
        let steps = steps.clone();
        move |_, args| {
            assert_eq!(args.thread_id, 3);
            assert_eq!(args.target_id, Some(0));
            steps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    for _ in 0..3 {
        cx.simulate_keystrokes("shift-f7");
        assert!(has_step_feedback(&workspace, cx));
        assert!(
            running
                .read_with(cx, |state, _| state.step_into_menu())
                .is_none()
        );
        assert_eq!(steps.load(Ordering::SeqCst), 0);
        workspace.update(cx, |workspace, cx| {
            workspace.dismiss_toast(&NotificationId::unique::<StepInSelection>(), cx);
        });
    }
    cx.simulate_keystrokes("shift-f7");
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert!(!has_step_feedback(&workspace, cx));
}

#[gpui::test]
async fn smart_step_tracks_same_name_calls_by_source_and_restores_focus(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    cx.simulate_accessibility_activation();
    duplicate_calls(&client);
    let steps = Arc::new(AtomicUsize::new(0));
    client.on_request::<StepIn, _>({
        let steps = steps.clone();
        move |_, args| {
            assert_eq!(args.thread_id, 3);
            assert_eq!(args.target_id, Some(91));
            steps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("paused source");
    let focus = cx.update(|window, cx| {
        let focus = editor.focus_handle(cx);
        focus.focus(window, cx);
        focus
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-f7");
    let first_menu = running
        .read_with(cx, |state, _| state.step_into_menu())
        .expect("first menu");
    assert_preview(&editor, Some(5..9), cx);
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        let tree = window.debug_a11y_tree_json().expect("menu accessibility");
        let tree: serde_json::Value =
            serde_json::from_str(&tree).expect("valid accessibility tree");
        let labels = tree["nodes"]
            .as_object()
            .expect("menu nodes")
            .values()
            .filter(|node| node["aria"]["role"] == "MenuItem")
            .filter_map(|node| node["aria"]["label"].as_str())
            .collect::<Vec<_>>();
        for label in [
            "1:6  ·  load()",
            "1:14  ·  load()",
            "#3  ·  read()",
            "#4  ·  read()",
        ] {
            assert!(labels.contains(&label), "missing {label} in {labels:?}");
        }
    });
    cx.simulate_keystrokes("down");
    assert_preview(&editor, Some(13..17), cx);
    cx.simulate_keystrokes("down");
    assert_preview(&editor, None, cx);
    cx.simulate_keystrokes("escape");
    assert!(cx.update(|window, _| focus.is_focused(window)));
    assert_eq!(steps.load(Ordering::SeqCst), 0);
    cx.simulate_keystrokes("shift-f7");
    first_menu.update_in(cx, |menu, window, cx| {
        menu.confirm(&menu::Confirm, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(steps.load(Ordering::SeqCst), 0);
    cx.simulate_keystrokes("down enter");
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert_preview(&editor, None, cx);
}

#[gpui::test]
async fn smart_step_invalidates_a_choice_on_frame_change_and_rejects_callers(
    cx: &mut TestAppContext,
) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    duplicate_calls(&client);
    client.on_request::<StepIn, _>(|_, _| panic!("a caller cannot step for the current frame"));
    cx.simulate_keystrokes("shift-f7");
    let menu = running
        .read_with(cx, |state, _| state.step_into_menu())
        .expect("top frame");
    let frames = running.read_with(cx, |state, _| state.stack_frame_list().clone());
    frames
        .update_in(cx, |frames, window, cx| {
            frames.go_to_stack_frame(57, window, cx)
        })
        .await
        .expect("caller");
    cx.run_until_parked();
    assert!(
        running
            .read_with(cx, |state, _| state.step_into_menu())
            .is_none()
    );
    menu.update_in(cx, |menu, window, cx| {
        menu.confirm(&menu::Confirm, window, cx)
    });
    cx.run_until_parked();
    client.on_request::<StepInTargets, _>(|_, _| panic!("a caller is not the current instruction"));
    cx.simulate_keystrokes("shift-f7");
    assert!(has_step_feedback(&workspace, cx));
    let session = running.read_with(cx, |state, _| state.session().clone());
    assert!(
        session.update(cx, |session, cx| session
            .step_in_targets(ThreadId(3), 57, cx)
            .is_none()),
        "A stack inspection frame must never be sent as the current instruction"
    );
    let ordinary = Arc::new(AtomicUsize::new(0));
    client.on_request::<StepIn, _>({
        let ordinary = ordinary.clone();
        move |_, args| {
            assert_eq!(args.target_id, None);
            ordinary.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    cx.simulate_keystrokes("f7");
    assert_eq!(ordinary.load(Ordering::SeqCst), 1);
}

#[gpui::test]
async fn smart_step_rejects_a_late_response_and_historical_target(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    duplicate_calls(&client);
    client.on_request::<StepIn, _>(|_, _| panic!("stale target"));
    let session = running.read_with(cx, |state, _| state.session().clone());
    let response = session.update(cx, |session, cx| {
        session
            .step_in_targets(ThreadId(3), 44, cx)
            .expect("target request")
    });
    client.fake_event(stopped()).await;
    cx.run_until_parked();
    session.update(cx, |session, cx| session.threads(cx));
    cx.run_until_parked();
    let frames = running.read_with(cx, |state, _| state.stack_frame_list().clone());
    for _ in 0..2 {
        frames.update_in(cx, |frames, window, cx| {
            frames.build_entries(true, window, cx)
        });
        cx.run_until_parked();
    }
    let old = response.await.expect("delayed targets");
    assert_eq!(
        session.read_with(cx, |session, _| session
            .top_step_in_frame(ThreadId(3))
            .map(|frame| frame.id)),
        Some(44)
    );
    assert!(!cx.update(|_, cx| old.is_current(&session, Some(ThreadId(3)), Some(44), cx)));
    session.update(cx, |session, cx| {
        session.step_in_selected(&old, 0, dap::SteppingGranularity::Line, cx);
        session.select_historic_snapshot(Some(0), cx);
        assert_eq!(session.active_snapshot_index(), Some(0));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-f7");
    assert!(has_step_feedback(&workspace, cx));
    assert_eq!(
        session.read_with(cx, |session, _| session.active_snapshot_index()),
        Some(0)
    );
}

#[gpui::test]
async fn smart_step_does_not_take_focus_back_after_leaving_the_source(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    duplicate_calls(&client);
    client.on_request::<StepIn, _>(|_, _| panic!("moved away from source"));
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("paused source");
    cx.update(|window, cx| editor.focus_handle(cx).focus(window, cx));
    cx.run_until_parked();
    let other = running.update_in(cx, |running, window, cx| {
        running.smart_step_into(window, cx);
        let focus = running.focus_handle(cx);
        focus.focus(window, cx);
        focus
    });
    cx.run_until_parked();
    assert!(cx.update(|window, _| other.is_focused(window)));
    assert!(
        running
            .read_with(cx, |state, _| state.step_into_menu())
            .is_none()
    );
    assert_preview(&editor, None, cx);
}

#[gpui::test]
async fn smart_step_does_not_publish_after_continue(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    duplicate_calls(&client);
    client.on_request::<StepIn, _>(|_, _| panic!("stale step request"));
    client.on_request::<dap::requests::Continue, _>(|_, args| {
        assert_eq!(args.thread_id, 3);
        Ok(dap::ContinueResponse {
            all_threads_continued: Some(true),
        })
    });
    running.update_in(cx, |running, window, cx| {
        running.smart_step_into(window, cx);
        running.continue_program(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        running.read_with(cx, |state, cx| state.thread_status(cx)),
        Some(ThreadStatus::Running)
    );
    assert!(
        running
            .read_with(cx, |state, _| state.step_into_menu())
            .is_none()
    );
    assert!(!has_step_feedback(&workspace, cx));
}

#[gpui::test]
async fn smart_step_skips_partial_utf16_ranges_and_closes_on_source_edit(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("paused source");
    client.on_request::<StepInTargets, _>(|_, _| {
        Ok(serde_json::from_value(json!({"targets":[
            {"id":1, "label":"load()", "line":1, "column":6},
            {"id":2, "label":"join()", "line":2, "column":8, "endLine":2, "endColumn":11},
            {"id":3, "label":"load()", "line":2, "column":12, "endLine":2, "endColumn":16}
        ]}))
        .expect("mixed targets"))
    });
    client.on_request::<StepIn, _>(|_, _| panic!("source changed"));
    cx.simulate_keystrokes("shift-f7");
    let menu = running
        .read_with(cx, |state, _| state.step_into_menu())
        .expect("mixed targets");
    assert_preview(&editor, None, cx);
    cx.simulate_keystrokes("down");
    assert_preview(&editor, None, cx);
    cx.simulate_keystrokes("down");
    assert_preview(&editor, Some(13..17), cx);
    let buffer = editor
        .read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
        .expect("file");
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, " ")], None, cx);
    });
    cx.run_until_parked();
    assert_preview(&editor, None, cx);
    assert!(
        running
            .read_with(cx, |state, _| state.step_into_menu())
            .is_none()
    );
    menu.update_in(cx, |menu, window, cx| {
        menu.confirm(&menu::Confirm, window, cx)
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn smart_step_switching_sessions_dismisses_the_previous_choice(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    duplicate_calls(&client);
    client.on_request::<StepIn, _>(|_, _| panic!("inactive session"));
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("paused source");
    cx.simulate_keystrokes("shift-f7");
    let old_menu = running
        .read_with(cx, |state, _| state.step_into_menu())
        .expect("first session menu");
    assert_preview(&editor, Some(5..9), cx);
    let window = cx.update(|window, _| {
        window
            .window_handle()
            .downcast::<workspace::MultiWorkspace>()
            .expect("workspace window")
    });
    let other = start_debug_session(&window, cx, |_| {}).expect("other session");
    assert_ne!(
        other.entity_id(),
        running.read_with(cx, |state, _| state.session().entity_id())
    );
    assert!(
        running
            .read_with(cx, |state, _| state.step_into_menu())
            .is_none()
    );
    assert_preview(&editor, None, cx);
    let focus = cx.update(|window, cx| window.focused(cx).expect("second session focus"));
    old_menu.update_in(cx, |menu, window, cx| {
        menu.confirm(&menu::Confirm, window, cx)
    });
    cx.run_until_parked();
    assert!(cx.update(|window, _| focus.is_focused(window)));
    assert_eq!(
        running.read_with(cx, |state, cx| state.thread_status(cx)),
        Some(ThreadStatus::Stopped)
    );
}

#[gpui::test]
async fn step_into_keeps_ordinary_stepping_for_an_empty_list(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        client,
        mut visual,
        ..
    } = paused(cx, true).await;
    let cx = &mut visual;
    client.on_request::<StepInTargets, _>(|_, _| {
        Ok(dap::StepInTargetsResponse {
            targets: Vec::new(),
        })
    });
    let steps = Arc::new(AtomicUsize::new(0));
    client.on_request::<StepIn, _>({
        let steps = steps.clone();
        move |_, args| {
            assert_eq!(args.thread_id, 3);
            assert_eq!(args.target_id, None);
            steps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    cx.simulate_keystrokes("f7");
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert!(!has_step_feedback(&workspace, cx));
}

#[gpui::test]
async fn step_into_reports_rejected_target_and_keeps_the_pause(cx: &mut TestAppContext) {
    let Paused {
        workspace,
        running,
        client,
        mut visual,
    } = paused(cx, true).await;
    let cx = &mut visual;
    client.on_request::<StepInTargets, _>(|_, args| {
        assert_eq!(args.frame_id, 44);
        Ok(serde_json::from_value(json!({"targets":[{"id":71,"label":"load"}]})).expect("target"))
    });
    let steps = Arc::new(AtomicUsize::new(0));
    client.on_request::<StepIn, _>({
        let steps = steps.clone();
        move |_, args| {
            assert_eq!(args.target_id, Some(71));
            assert_eq!(args.thread_id, 3);
            steps.fetch_add(1, Ordering::SeqCst);
            Err(dap::ErrorResponse { error: None })
        }
    });
    assert!(!has_step_feedback(&workspace, cx));
    cx.simulate_keystrokes("f7");
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert_eq!(
        running.read_with(cx, |state, cx| state.thread_status(cx)),
        Some(ThreadStatus::Stopped)
    );
    assert!(has_step_feedback(&workspace, cx));
}
