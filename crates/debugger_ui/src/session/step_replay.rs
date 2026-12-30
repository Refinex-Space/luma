#![expect(clippy::result_large_err)]

use crate::debugger_panel::DebugPanel;
use anyhow::{Context as _, Result, ensure};
use dap::{FakeAdapter, client::DebugAdapterClient, requests};
use gpui::{AnyWindowHandle, App, Entity, Focusable as _, VisualTestAppContext};
use project::debugger::session::{Session, SessionStateEvent};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use workspace::{Workspace, dock::Panel as _};

fn configure(
    client: &DebugAdapterClient,
    frame: dap::StackFrame,
    targets: Vec<dap::StepInTarget>,
    selected: Arc<AtomicU64>,
) {
    client.on_request::<requests::Initialize, _>(|_, _| {
        Ok(dap::Capabilities {
            supports_step_in_targets_request: Some(true),
            ..Default::default()
        })
    });
    client.on_request::<requests::Launch, _>(|_, _| Ok(()));
    client.on_request::<requests::SetExceptionBreakpoints, _>(|_, _| {
        Ok(dap::SetExceptionBreakpointsResponse { breakpoints: None })
    });
    client.on_request::<requests::SetBreakpoints, _>(|_, _| {
        Ok(dap::SetBreakpointsResponse {
            breakpoints: Vec::new(),
        })
    });
    client.on_request::<requests::Disconnect, _>(|_, _| Ok(()));
    client.on_request::<requests::Threads, _>(|_, _| {
        Ok(dap::ThreadsResponse {
            threads: vec![dap::Thread {
                id: 1,
                name: "main".into(),
            }],
        })
    });
    client.on_request::<requests::Scopes, _>(|_, _| Ok(dap::ScopesResponse { scopes: Vec::new() }));
    let frame_id = frame.id;
    client.on_request::<requests::StackTrace, _>(move |_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame.clone()],
            total_frames: Some(1),
        })
    });
    client.on_request::<requests::StepInTargets, _>(move |_, args| {
        assert_eq!(args.frame_id, frame_id);
        Ok(dap::StepInTargetsResponse {
            targets: targets.clone(),
        })
    });
    client.on_request::<requests::StepIn, _>(move |_, args| {
        assert_eq!(args.thread_id, 1);
        selected.store(args.target_id.unwrap_or(u64::MAX), Ordering::Release);
        Ok(())
    });
}

fn wait<T>(
    cx: &mut VisualTestAppContext,
    stage: &str,
    ready: impl Fn(&App) -> Option<T>,
) -> Result<T> {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        if let Some(result) = cx.read(&ready) {
            return Ok(result);
        }
        ensure!(
            start.elapsed() < Duration::from_secs(8),
            "Debugger replay timed out at {stage}"
        );
        cx.advance_clock(Duration::from_millis(10));
        std::thread::yield_now();
    }
}

/// Exercises the native debugger UI with the isolated Spring Guides reactor.
/// The fake transport supplies DAP responses without launching a project JVM.
pub fn run(
    workspace: &Entity<Workspace>,
    handle: AnyWindowHandle,
    source: &Path,
    cx: &mut VisualTestAppContext,
    mut capture: impl FnMut(&str, &mut VisualTestAppContext) -> Result<()>,
) -> Result<()> {
    let (panel, path) = cx.read(|cx| {
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        ensure!(
            project.is_local() && !project.is_shared(),
            "Expected isolated local workspace"
        );
        let path = project
            .find_project_path(source, cx)
            .context("Missing test source")?;
        let panel = workspace
            .panel::<DebugPanel>(cx)
            .context("Missing debugger")?;
        ensure!(
            panel.read(cx).active_session().is_none(),
            "Expected an idle debugger"
        );
        anyhow::Ok((panel, path))
    })?;
    let tree = path.worktree_id;
    let opening = cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(path, None, true, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let opened = cx.foreground_executor.block_test(opening);
    cx.background_executor.forbid_parking();
    let editor = opened?
        .downcast::<editor::Editor>()
        .context("Expected a test editor")?;
    let text = cx.read(|cx| editor.read(cx).text(cx));
    let (line, calls) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("assertThat(myService.message()).isNotNull()"))
        .context("Missing nested invocation in MyServiceTest")?;
    let line = line as u64 + 1;
    let frame: dap::StackFrame = serde_json::from_value(json!({
        "id":44, "name":"MyServiceTest.contextLoads", "source":{"path":source}, "line":line, "column":3
    }))?;
    let targets = [(7, "assertThat"), (19, "message"), (30, "isNotNull")]
        .into_iter()
        .map(|(id, name)| {
            let offset = calls.find(name).context("Unknown call")?;
            let column = calls
                .get(..offset)
                .context("Call boundary")?
                .encode_utf16()
                .count() as u64
                + 1;
            anyhow::Ok(dap::StepInTarget {
                id,
                label: format!("{name}()"),
                line: Some(line),
                column: Some(column),
                end_line: Some(line),
                end_column: Some(column + name.encode_utf16().count() as u64),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let selected = Arc::new(AtomicU64::new(0));
    let _observer = cx.update({
        let selected = selected.clone();
        move |cx| {
            cx.observe_new::<Session>(move |session, _, cx| {
                if session.adapter().as_ref() != FakeAdapter::ADAPTER_NAME {
                    return;
                }
                let (frame, targets, selected) = (frame.clone(), targets.clone(), selected.clone());
                cx.subscribe_self(move |session, event: &SessionStateEvent, _| {
                    if matches!(event, SessionStateEvent::Running)
                        && let Some(client) = session.adapter_client()
                    {
                        configure(&client, frame.clone(), targets.clone(), selected.clone());
                    }
                })
                .detach();
            })
        }
    });
    let position = cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.close_panel::<DebugPanel>(window, cx)
        });
        editor.focus_handle(cx).focus(window, cx);
        let position = panel.read(cx).position(window, cx);
        panel.update(cx, |panel, cx| {
            panel.start_session(
                task::DebugScenario {
                    label: "MyServiceTest.contextLoads".into(),
                    adapter: FakeAdapter::ADAPTER_NAME.into(),
                    build: None,
                    config: json!({"request":"launch"}),
                    tcp_connection: None,
                },
                Default::default(),
                None,
                Some(tree),
                window,
                cx,
            )
        });
        position
    })?;
    let running = wait(cx, "launch", |cx| {
        let active = panel.read(cx).active_session()?;
        let running = active.read(cx).running_state().clone();
        running
            .read(cx)
            .session()
            .read(cx)
            .is_started()
            .then_some(running)
    })?;
    let session = cx.read(|cx| running.read(cx).session().clone());
    let client = cx
        .read(|cx| session.read(cx).adapter_client())
        .context("Missing test adapter")?;
    cx.foreground_executor
        .block_test(
            client.fake_event(dap::messages::Events::Stopped(dap::StoppedEvent {
                reason: dap::StoppedEventReason::Breakpoint,
                description: None,
                thread_id: Some(1),
                preserve_focus_hint: None,
                text: None,
                all_threads_stopped: Some(true),
                hit_breakpoint_ids: None,
            })),
        );
    cx.update(|cx| session.update(cx, |session, cx| session.threads(cx)));
    wait(cx, "stack", |cx| {
        (running.read(cx).selected_stack_frame_id(cx) == Some(44)).then_some(())
    })?;
    capture("20a-paused", cx)?;
    let (more, before) = cx.update_window(handle, |_, window, cx| {
        let viewport = window.viewport_size();
        (
            gpui::point(
                viewport.width - gpui::px(79.),
                viewport.height - gpui::px(315.),
            ),
            window.focused(cx),
        )
    })?;
    cx.simulate_click(handle, more, gpui::Modifiers::none());
    for _ in 0..3 {
        cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))?;
        cx.run_until_parked();
    }
    capture("20b-debug-actions", cx)?;
    ensure!(
        cx.update_window(handle, |_, window, cx| window
            .focused(cx)
            .is_some_and(|focus| Some(focus) != before))?,
        "The debugger menu did not receive focus"
    );
    cx.simulate_keystrokes(handle, "escape");
    cx.run_until_parked();
    ensure!(
        cx.read(
            |cx| running.read(cx).selected_stack_frame_id(cx) == Some(44)
                && !session.read(cx).is_terminated()
        ),
        "Dismissing the toolbar menu must keep the paused session"
    );
    let show = |cx: &mut VisualTestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            running.update(cx, |state, cx| state.step_into(window, cx));
        })?;
        wait(cx, "step-in menu", |cx| running.read(cx).step_into_menu())
    };
    let first = show(cx)?;
    ensure!(
        cx.read(|cx| first.read(cx).selected_index() == Some(1)),
        "Expected the first call"
    );
    capture("21-step-targets", cx)?;
    cx.simulate_keystrokes(handle, "escape");
    ensure!(
        cx.read(|cx| running.read(cx).step_into_menu().is_none())
            && selected.load(Ordering::Acquire) == 0,
        "Cancelling the chooser must leave the debuggee paused"
    );
    let second = show(cx)?;
    cx.simulate_keystrokes(handle, "down");
    ensure!(
        cx.read(|cx| second.read(cx).selected_index() == Some(2)),
        "Expected message()"
    );
    capture("22-step-selected", cx)?;
    cx.simulate_keystrokes(handle, "enter");
    wait(cx, "targeted step", |_| {
        (selected.load(Ordering::Acquire) != 0).then_some(())
    })?;
    ensure!(
        selected.load(Ordering::Acquire) == 19,
        "Wrong step-in target"
    );
    let end = cx.update(|cx| session.update(cx, |session, cx| session.shutdown(cx)));
    cx.foreground_executor.block_test(end);
    wait(cx, "restored layout", |cx| {
        (!workspace
            .read(cx)
            .dock_at_position(position)
            .read(cx)
            .is_open())
        .then_some(())
    })?;
    capture("23-debug-restored", cx)?;
    Ok(())
}
