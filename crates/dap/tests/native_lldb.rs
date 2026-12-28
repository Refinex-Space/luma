#![cfg(target_os = "macos")]

use anyhow::{Context as _, Result, bail, ensure};
use dap::{
    adapters::DebugAdapterBinary,
    client::{DebugAdapterClient, SessionId},
    messages::{Events, Message},
    requests,
};
use futures::FutureExt as _;
use gpui::TestAppContext;
use serde_json::{Value, json};
use smol::channel::{Receiver, unbounded};
use std::{path::Path, time::Duration};
use util::{command::new_command, test::TempTree};

const C_SAMPLE: &str = r#"static int add(int left, int right) {
    int sum = left + right;
    return sum;
}
int main(void) {
    return add(19, 23) == 42 ? 0 : 1;
}
"#;

const PYTHON_SAMPLE: &str = r#"def add(left, right):
    sum = left + right
    return sum

def main():
    if add(19, 23) != 42:
        raise SystemExit(1)

main()
"#;

const BREAKPOINT_LINE: u64 = 3;

#[derive(Clone, Copy)]
enum Scenario {
    LldbSymbols,
    LldbLaunch,
    Debugpy,
}

impl Scenario {
    fn adapter_id(self) -> &'static str {
        match self {
            Self::LldbSymbols | Self::LldbLaunch => "lldb-dap",
            Self::Debugpy => "debugpy",
        }
    }
}

// A unit test or a build with dap/test-support would replace stdio with FakeTransport.
#[gpui::test]
#[ignore = "requires Xcode clang and lldb-dap on macOS"]
async fn native_lldb_symbols(cx: &mut TestAppContext) {
    run(cx, Scenario::LldbSymbols)
        .await
        .expect("native LLDB symbols");
}

#[gpui::test]
#[ignore = "requires Xcode and permission to debug local child processes without interaction"]
async fn native_lldb_stdio(cx: &mut TestAppContext) {
    run(cx, Scenario::LldbLaunch)
        .await
        .expect("native LLDB DAP session");
}

#[gpui::test]
#[ignore = "requires LUMA_DEBUGPY_PYTHON and LUMA_DEBUGPY_ADAPTER pointing to debugpy/adapter/__main__.py"]
async fn native_debugpy_stdio(cx: &mut TestAppContext) {
    run(cx, Scenario::Debugpy)
        .await
        .expect("debugpy DAP session");
}

fn prepare_debugpy(root: &Path, arguments: &mut Vec<String>) -> Result<Value> {
    let python = std::env::var("LUMA_DEBUGPY_PYTHON").context("missing LUMA_DEBUGPY_PYTHON")?;
    let adapter = std::env::var("LUMA_DEBUGPY_ADAPTER").context("missing LUMA_DEBUGPY_ADAPTER")?;
    let adapter = Path::new(&adapter);
    ensure!(
        Path::new(&python).is_absolute() && Path::new(&python).is_file(),
        "expected an absolute Python executable path"
    );
    ensure!(
        adapter.is_absolute()
            && adapter.ends_with("debugpy/adapter/__main__.py")
            && adapter.is_file(),
        "expected an absolute debugpy/adapter/__main__.py path"
    );
    let directory = adapter
        .parent()
        .and_then(Path::to_str)
        .context("missing adapter directory")?;
    // debugpy starts its launcher with the same interpreter but without inheriting its flags.
    arguments.extend([
        "PYTHONNOUSERSITE=1".into(),
        "PYTHONDONTWRITEBYTECODE=1".into(),
        python.clone(),
        "-I".into(),
        "-B".into(),
        "-S".into(),
        directory.into(),
    ]);
    Ok(json!({
        "request": "launch",
        "type": "debugpy",
        "program": root.join("sample.py"),
        "cwd": root,
        "python": [python, "-I", "-B", "-S"],
        "console": "internalConsole",
        "debugAdapterHost": "127.0.0.1",
        "subProcess": false,
        "qt": "none"
    }))
}

async fn prepare_lldb(
    root: &Path,
    environment: &[(&str, &str)],
    arguments: &mut Vec<String>,
    launch: bool,
) -> Result<Value> {
    if launch {
        // An unattended debugserver can otherwise wait indefinitely for a system dialog.
        let status = new_command("/usr/sbin/DevToolsSecurity")
            .env_clear()
            .envs(environment.iter().copied())
            .arg("-status")
            .output()
            .await?;
        ensure!(
            status.status.success()
                && String::from_utf8_lossy(&status.stdout).contains("is currently enabled"),
            "noninteractive debugging unavailable, run only native_lldb_symbols"
        );
    }
    let xcrun = async |args: &[&str]| {
        let output = new_command("/usr/bin/xcrun")
            .env_clear()
            .envs(environment.iter().copied())
            .current_dir(root)
            .kill_on_drop(true)
            .args(args)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "xcrun {args:?} failed: {}",
            output.status
        );
        anyhow::Ok(String::from_utf8(output.stdout)?)
    };
    let adapter = xcrun(&["--find", "lldb-dap"]).await?;
    ensure!(Path::new(adapter.trim()).is_absolute(), "missing lldb-dap");
    xcrun(&["clang", "-g", "-O0", "sample.c", "-o", "sample"]).await?;

    arguments.push(adapter.trim().to_owned());
    arguments.extend([
        "--pre-init-command".into(),
        "settings set symbols.enable-external-lookup false".into(),
        "--repl-mode".into(),
        "command".into(),
    ]);
    Ok(json!({
        "program": root.join("sample"),
        "cwd": root,
        "disableASLR": false
    }))
}

async fn run(cx: &mut TestAppContext, scenario: Scenario) -> Result<()> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = settings::SettingsStore::test(cx);
        cx.set_global(settings);
    });
    let (file, sample) = match scenario {
        Scenario::LldbSymbols | Scenario::LldbLaunch => ("sample.c", C_SAMPLE),
        Scenario::Debugpy => ("sample.py", PYTHON_SAMPLE),
    };
    let fixture = TempTree::new(json!({ (file): sample }));
    let root = fixture.path().to_str().context("non-UTF-8 fixture path")?;
    let environment = [
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        ("HOME", root),
        ("CFFIXED_USER_HOME", root),
        ("TMPDIR", root),
    ];
    // DebugAdapterBinary only adds environment variables. Clear inherited settings
    // before exec so the adapter and sample use only the temporary home.
    let mut arguments = vec!["-i".to_owned()];
    arguments.extend(environment.map(|(key, value)| format!("{key}={value}")));
    let configuration = match scenario {
        Scenario::LldbSymbols | Scenario::LldbLaunch => {
            prepare_lldb(
                fixture.path(),
                &environment,
                &mut arguments,
                matches!(scenario, Scenario::LldbLaunch),
            )
            .await?
        }
        Scenario::Debugpy => prepare_debugpy(fixture.path(), &mut arguments)?,
    };
    let binary = DebugAdapterBinary {
        command: Some("/usr/bin/env".into()),
        arguments,
        envs: Default::default(),
        connection: None,
        cwd: Some(fixture.path().to_owned()),
        request_args: dap::StartDebuggingRequestArguments {
            request: dap::StartDebuggingRequestArgumentsRequest::Launch,
            configuration,
        },
    };
    let (sender, events) = unbounded();
    let client = DebugAdapterClient::start(
        SessionId(1),
        binary,
        Box::new(move |message| {
            if let Message::Event(event) = message
                && matches!(
                    event.as_ref(),
                    Events::Initialized(_)
                        | Events::Stopped(_)
                        | Events::Exited(_)
                        | Events::Terminated(_)
                )
                && sender.try_send(event).is_err()
            {
                log::trace!("DAP test receiver closed");
            }
        }),
        &mut cx.to_async(),
    )
    .await?;
    ensure!(client.has_adapter_logs(), "run without dap/test-support");
    let source = fixture.path().join(file);
    let result = futures::select_biased! {
        result = exercise(&client, &events, &source, scenario).fuse() => result,
        _ = cx.executor().timer(Duration::from_secs(12)).fuse() => Err(anyhow::anyhow!("{} session timed out", scenario.adapter_id())),
    };
    let disconnect = client.request::<requests::Disconnect>(dap::DisconnectArguments {
        restart: None,
        terminate_debuggee: Some(true),
        suspend_debuggee: None,
    });
    let cleanup = futures::select_biased! {
        result = disconnect.fuse() => result,
        _ = cx.executor().timer(Duration::from_secs(2)).fuse() => Err(anyhow::anyhow!("{} disconnect timed out", scenario.adapter_id())),
    };
    if let Err(error) = result {
        return match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!("disconnect failed: {cleanup_error}"))),
        };
    }
    cleanup.context("disconnect")?;
    println!("{} disconnected", scenario.adapter_id());
    Ok(())
}

async fn inspect_symbols(client: &DebugAdapterClient) -> Result<()> {
    let command = async |expression: &str| {
        let response = client
            .request::<requests::Evaluate>(serde_json::from_value(json!({
                "context": "repl",
                "expression": expression
            }))?)
            .await?;
        ensure!(
            !response.result.contains("error:"),
            "LLDB failed to evaluate {expression}"
        );
        anyhow::Ok(response.result)
    };
    command("target create ./sample").await?;
    let breakpoint = command(&format!(
        "breakpoint set --file sample.c --line {BREAKPOINT_LINE}"
    ))
    .await?;
    ensure!(
        breakpoint.contains("add") && breakpoint.contains(&format!("sample.c:{BREAKPOINT_LINE}")),
        "source breakpoint did not resolve to add"
    );
    println!(
        "LLDB resolved a source breakpoint to add at sample.c:{BREAKPOINT_LINE} without launching the sample"
    );
    Ok(())
}

async fn exercise(
    client: &DebugAdapterClient,
    events: &Receiver<Box<Events>>,
    source: &Path,
    scenario: Scenario,
) -> Result<()> {
    let capabilities = client
        .request::<requests::Initialize>(serde_json::from_value(json!({
            "adapterID": scenario.adapter_id(),
            "clientID": "luma",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "supportsRunInTerminalRequest": false
        }))?)
        .await
        .context("initialize")?;
    ensure!(capabilities.supports_configuration_done_request == Some(true));
    println!(
        "{} initialized over production stdio",
        scenario.adapter_id()
    );
    if matches!(scenario, Scenario::LldbSymbols) {
        return inspect_symbols(client).await;
    }

    // An adapter can defer its launch response until configurationDone.
    let launch = client.request::<requests::Launch>(dap::LaunchRequestArguments {
        raw: client.binary().request_args.configuration.clone(),
    });
    let configure = async {
        ensure!(
            matches!(*events.recv().await?, Events::Initialized(_)),
            "expected initialized"
        );
        let response = client
            .request::<requests::SetBreakpoints>(serde_json::from_value(json!({
                "source": { "path": source },
                "breakpoints": [{ "line": BREAKPOINT_LINE }]
            }))?)
            .await?;
        ensure!(
            matches!(response.breakpoints.as_slice(), [point] if point.verified),
            "unverified breakpoint"
        );
        client
            .request::<requests::ConfigurationDone>(dap::ConfigurationDoneArguments {})
            .await
    };
    futures::try_join!(launch, configure).context("launch and set breakpoint")?;
    let file = source
        .file_name()
        .context("missing sample filename")?
        .to_string_lossy();
    println!("Launched sample and verified {file}:{BREAKPOINT_LINE}");

    let Events::Stopped(stop) = *events.recv().await? else {
        bail!("no breakpoint stop");
    };
    ensure!(
        stop.reason == dap::StoppedEventReason::Breakpoint,
        "unexpected stop: {:?}",
        stop.reason
    );
    let thread_id = stop.thread_id.context("missing stopped thread")?;
    let threads = client
        .request::<requests::Threads>(dap::ThreadsArgument {})
        .await?;
    ensure!(threads.threads.iter().any(|thread| thread.id == thread_id));
    let stack = client
        .request::<requests::StackTrace>(dap::StackTraceArguments {
            thread_id,
            start_frame: Some(0),
            levels: Some(2),
            format: None,
        })
        .await?;
    let [frame, caller, ..] = stack.stack_frames.as_slice() else {
        bail!("missing sample stack frames");
    };
    ensure!(
        frame.name == "add" && caller.name == "main",
        "unexpected stack frames"
    );
    ensure!(frame.line == BREAKPOINT_LINE);
    ensure!(
        frame
            .source
            .as_ref()
            .and_then(|source| source.path.as_deref())
            == source.to_str()
    );
    println!(
        "Breakpoint hit on the stopped thread, stack add at {file}:{} called by main",
        frame.line
    );

    let scopes = client
        .request::<requests::Scopes>(dap::ScopesArguments { frame_id: frame.id })
        .await?;
    let locals = scopes
        .scopes
        .iter()
        .find(|scope| {
            scope.presentation_hint == Some(dap::ScopePresentationHint::Locals)
                || scope.name == "Locals"
        })
        .context("missing locals")?;
    let variables = client
        .request::<requests::Variables>(dap::VariablesArguments {
            variables_reference: locals.variables_reference,
            filter: None,
            start: None,
            count: None,
            format: None,
        })
        .await?;
    let sum = variables
        .variables
        .iter()
        .find(|variable| variable.name == "sum")
        .context("missing local sum")?;
    ensure!(sum.value == "42", "wrong result for 19 + 23");
    println!("Locals contain sum = {}", sum.value);

    client
        .request::<requests::Continue>(dap::ContinueArguments {
            thread_id,
            single_thread: None,
        })
        .await?;
    let Events::Exited(exit) = *events.recv().await? else {
        bail!("expected exited after continue");
    };
    ensure!(exit.exit_code == 0, "sample exited with {}", exit.exit_code);
    ensure!(
        matches!(*events.recv().await?, Events::Terminated(_)),
        "missing terminated event"
    );
    println!("Continued, received exited(0) and terminated");
    Ok(())
}
