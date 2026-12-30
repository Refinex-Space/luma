use super::*;
use crate::debugger::session::ThreadStatus;
use dap::SteppingGranularity;

rpc!(Variables, "variables");
rpc!(ExceptionInfo, "exceptionInfo");

const SOURCE: &str = "application/src/main/java/sample/launch/DebugJourney.java";

#[gpui::test]
#[ignore = "Requires the isolated T20 Spring Guides reactor with real JDT LS and Java Debug Server"]
async fn real_java_step_into_and_exception(cx: &mut TestAppContext) {
    exercise(cx).await.expect("Java debugger controls");
}

async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T20_JOURNEY").context("Isolated T20 fixture")?);
    let file = folder.join("reactor").join(SOURCE);
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t20-journey-"))
            && std::env::current_dir()? == folder
            && paths::home_dir() == &folder.join("home")
            && std::env::temp_dir() == folder.join("tmp")
            && file.canonicalize()? == file
            && std::fs::read(&file)? == include_bytes!("../fixtures/launch/DebugJourney.java"),
        "Use the verified debug sample and a temporary workspace"
    );
    let (project, tree, server) = isolated_project(&folder, cx).await?;
    let result = async {
        let mut launch = project
            .update(cx, |project, cx| {
                project.java_main_in_file(tree, file.clone(), cx)
            })
            .await?
            .context("Missing DebugJourney entry point")?;
        ensure!(
            launch.config["moduleDirectory"] == "application"
                && launch.config["mainClass"] == "sample.launch.DebugJourney"
        );
        launch.config["args"] = json!(["--uncaught"]);
        launch.config["vmArgs"] = json!([
            "-Djava.awt.headless=true",
            "-XX:ActiveProcessorCount=2",
            format!("-Duser.home={}", paths::home_dir().display()),
            format!("-Djava.io.tmpdir={}", std::env::temp_dir().display())
        ]);
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&file, cx))
            .await?;
        let position =
            buffer.read_with(cx, |source, _| source.anchor_after(text::Point::new(23, 0)));
        let store = project.read_with(cx, |project, cx| {
            project.dap_store().read(cx).breakpoint_store().clone()
        });
        store.update(cx, |store, cx| {
            store.toggle_breakpoint(
                buffer.clone(),
                BreakpointWithPosition {
                    position,
                    bp: Breakpoint::new_standard(),
                },
                BreakpointEditAction::Toggle,
                cx,
            );
        });
        run_session(&project, tree, launch, ExpectedStop::Journey, cx).await
    }
    .await;
    if let Some(task) = server.shutdown() {
        task.await.context("JDT shutdown")?;
    }
    result
}

async fn frame_at(
    session: &Entity<Session>,
    thread: ThreadId,
    method: &str,
    line: u64,
    cx: &mut TestAppContext,
) -> Result<dap::StackFrame> {
    let start = Instant::now();
    loop {
        let frame = session.update(cx, |state, cx| {
            ensure!(
                !state.is_terminated(),
                "Session ended before {method}:{line}"
            );
            if state.thread_status(thread) != ThreadStatus::Stopped {
                return Ok(None);
            }
            state.threads(cx);
            state.stack_frames(thread, cx)?;
            anyhow::Ok(state.top_step_in_frame(thread).cloned())
        })?;
        if let Some(frame) = &frame
            && frame.name.contains(method)
            && frame.line == line
        {
            let source = frame
                .source
                .as_ref()
                .and_then(|source| source.path.as_deref())
                .context("No source for paused Java frame")?;
            let path = crate::java_project::parse_java_uri(source)
                .and_then(|uri| uri.to_file_path().ok())
                .unwrap_or_else(|| PathBuf::from(source));
            ensure!(path == std::env::current_dir()?.join("reactor").join(SOURCE));
            return Ok(frame.clone());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(12),
            "Expected {method}:{line}, actual frame {:?}",
            frame.as_ref().map(|frame| (&frame.name, frame.line))
        );
        tick(cx).await;
    }
}

async fn next_stop(
    stops: &async_channel::Receiver<ThreadId>,
    thread: ThreadId,
    cx: &TestAppContext,
) -> Result<()> {
    let start = Instant::now();
    loop {
        if let Ok(stopped) = stops.try_recv() {
            ensure!(stopped == thread, "Stopped in a different thread");
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(15),
            "No subsequent pause"
        );
        tick(cx).await;
    }
}

pub(super) async fn select_and_continue(
    session: &Entity<Session>,
    thread: ThreadId,
    stops: &async_channel::Receiver<ThreadId>,
    cx: &mut TestAppContext,
) -> Result<()> {
    let main = frame_at(session, thread, "DebugJourney.main", 24, cx).await?;
    let targets = session
        .update(cx, |state, cx| state.step_in_targets(thread, main.id, cx))
        .context("The Java adapter did not advertise stepInTargets")?
        .await?;
    let calls = targets.targets();
    println!(
        "JDT targets {:?}",
        calls
            .iter()
            .map(|call| (&call.label, call.line, call.column, call.end_column))
            .collect::<Vec<_>>()
    );
    let credit = calls
        .iter()
        .position(|call| call.label.contains("credit"))
        .context("Missing credit")?;
    ensure!(calls.iter().any(|call| call.label.contains("debit")));
    let client = session
        .read_with(cx, |session, _| session.adapter_client())
        .context("DAP")?;
    let runtime = client
        .request::<Evaluate>(json!({
            "expression":"java.lang.management.ManagementFactory.getRuntimeMXBean().getName()",
            "frameId":main.id,
            "context":"watch"
        }))
        .await?;
    let pid = runtime["result"]
        .as_str()
        .and_then(|name| name.trim_matches('"').split_once('@'))
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
        .context("Missing runtime PID")?;
    ensure!(session.read_with(cx, |session, _| session.process_id()) == Some(pid));
    println!("The launched Java PID matches the suspended JVM");
    session.update(cx, |state, cx| {
        state.step_in_selected(&targets, credit, SteppingGranularity::Line, cx);
    });
    next_stop(stops, thread, cx).await?;
    let second = frame_at(session, thread, "DebugJourney.credit", 49, cx).await?;
    ensure!(!cx.update(|cx| targets.is_current(session, Some(thread), Some(main.id), cx)));
    let scopes = client
        .request::<Scopes>(json!({"frameId":second.id}))
        .await?;
    let locals = scopes["scopes"]
        .as_array()
        .and_then(|scopes| scopes.first())
        .and_then(|scope| scope["variablesReference"].as_u64())
        .context("Missing local variables")?;
    let variables = client
        .request::<Variables>(json!({"variablesReference":locals}))
        .await?;
    ensure!(
        variables["variables"]
            .as_array()
            .is_some_and(|values| values
                .iter()
                .any(|value| value["name"] == "amount" && value["value"] == "20")),
        "Missing credit argument"
    );
    session.update(cx, |state, cx| {
        state.step_over(thread, SteppingGranularity::Line, cx)
    });
    next_stop(stops, thread, cx).await?;
    let updated = frame_at(session, thread, "DebugJourney.credit", 50, cx).await?;
    let value = client
        .request::<Evaluate>(
            json!({"expression":"adjusted", "frameId":updated.id, "context":"watch"}),
        )
        .await?;
    ensure!(
        value["result"] == "24",
        "Updated variable did not reach the current frame"
    );
    println!("Verified selected credit:49, amount=20, step over to credit:50, adjusted=24");
    let filters = session.read_with(cx, |session, _| {
        session
            .exception_breakpoints()
            .map(|(filter, enabled)| (filter.filter.clone(), *enabled))
            .collect::<Vec<_>>()
    });
    ensure!(
        filters.iter().any(|(name, _)| name == "uncaught"),
        "Missing uncaught filter: {filters:?}"
    );
    session.update(cx, |session, cx| {
        for (name, enabled) in filters {
            if enabled != (name == "uncaught") {
                session.toggle_exception_breakpoint(&name, cx);
            }
        }
        session.step_out(thread, SteppingGranularity::Line, cx);
    });
    next_stop(stops, thread, cx).await?;
    frame_at(session, thread, "DebugJourney.main", 24, cx).await?;
    session.update(cx, |state, cx| state.continue_program(thread, cx));
    next_stop(stops, thread, cx).await?;
    frame_at(session, thread, "DebugJourney.review", 61, cx).await?;
    ensure!(
        session.read_with(cx, |state, _| {
            matches!(
                state.pause_reason(),
                Some(dap::StoppedEventReason::Exception)
            )
        }),
        "The exception pause was labelled as a step or breakpoint"
    );
    let exception = client
        .request::<ExceptionInfo>(json!({"threadId":thread.0}))
        .await?;
    ensure!(
        exception["exceptionId"]
            .as_str()
            .is_some_and(|name| name.contains("IllegalStateException")),
        "Unexpected exception type"
    );
    println!("Verified step out, resume, uncaught IllegalStateException at review:61");
    session.update(cx, |state, cx| state.continue_program(thread, cx));
    Ok(())
}

pub(super) async fn check_output(session: &Entity<Session>, cx: &TestAppContext) -> Result<()> {
    let start = Instant::now();
    loop {
        let output = session.read_with(cx, |state, _| {
            state
                .output(Default::default())
                .0
                .map(|event| event.output.as_str())
                .collect::<String>()
        });
        if output.contains("total=42") && output.contains("IllegalStateException: review total 42")
        {
            ensure!(!output.contains("after review"));
            let code = session.read_with(cx, |session, _| session.process_exit_code());
            if code.is_none() && start.elapsed() < Duration::from_secs(3) {
                tick(cx).await;
                continue;
            }
            ensure!(
                code == Some(1),
                "Expected uncaught exception exit code 1, got {code:?}"
            );
            println!("Verified process output and exception before shutdown, JVM exit code 1");
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Missing Java stdout or exception"
        );
        tick(cx).await;
    }
}
