pub(crate) use super::fixture::isolated_project;
use super::*;
use crate::{
    debugger::{
        breakpoint_store::{Breakpoint, BreakpointEditAction, BreakpointWithPosition},
        session::{Session, SessionEvent, SessionQuirks, ThreadId},
    },
    maven::{MavenStatus, test_run::TestStatus},
};
use gpui::{BorrowAppContext as _, TestAppContext};
use sha2::{Digest as _, Sha256};
use std::time::Instant;

macro_rules! rpc {
    ($name:ident,$command:literal) => {
        enum $name {}
        impl dap::requests::Request for $name {
            type Arguments = Value;
            type Response = Value;
            const COMMAND: &'static str = $command;
        }
    };
}
rpc!(Threads, "threads");
rpc!(Stack, "stackTrace");
rpc!(Evaluate, "evaluate");
rpc!(Scopes, "scopes");

mod journey;
mod parameterized;

#[gpui::test]
#[ignore = "requires the isolated T09, JDT LS, Java Debug Server and Spring Guides fixture"]
async fn real_boot_session(cx: &mut TestAppContext) {
    exercise(cx).await.expect("real Java Debug Server");
}

#[gpui::test]
#[ignore = "requires the isolated T19 dual-module fixture, JDT LS and JDKs 17 and 21"]
async fn real_dual_session(cx: &mut TestAppContext) {
    exercise_dual(cx)
        .await
        .expect("real dual-module Java Debug Server");
}

const PROBE: &str = "src/main/java/sample/launch/LaunchProbe.java";
const PROBE_SHA256: &str = "e88f529e5b6bd80cdc2f9c0a230a79feda98cd8abc2255ebfe24619a4a5c2cef";

async fn exercise_dual(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T19_DUAL").context("Missing explicit T19 fixture")?);
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t19-dual-"))
            && folder.canonicalize()? == folder
            && std::env::current_dir()? == folder
            && paths::home_dir() == &folder.join("home")
            && std::env::temp_dir() == folder.join("tmp"),
        "Expected an isolated T19 workspace, home and temporary directory"
    );
    let root = folder.join("reactor");
    for module in ["application", "library"] {
        let file = root.join(module).join(PROBE);
        ensure!(
            file.canonicalize()? == file
                && format!("{:x}", Sha256::digest(std::fs::read(&file)?)) == PROBE_SHA256,
            "Unexpected {module} probe"
        );
    }
    let spec: Value = serde_json::from_slice(&std::fs::read(folder.join("setup.json"))?)?;
    let settings: settings::JdkSettingsContent = serde_json::from_value(json!({
        "projects":{(root.to_str().context("reactor path")?):{
            "sdk":spec["jdk"],"modules":{"library":{"sdk":spec["other"]}}
        }}
    }))?;
    let (project, tree, server) = isolated_project(&folder, cx).await?;
    cx.update(|cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| content.jdk = Some(settings));
        });
    });
    let result = run_dual(&project, tree, &root, cx).await;
    if let Some(task) = server.shutdown() {
        task.await.context("Failed to stop T19 JDT LS")?;
    }
    result
}

async fn run_dual(
    project: &Entity<Project>,
    tree: WorktreeId,
    root: &Path,
    cx: &mut TestAppContext,
) -> Result<()> {
    let catalog = project
        .update(cx, |project, cx| project.java_catalog(tree, cx))
        .await?;
    let probes = catalog
        .applications
        .iter()
        .filter(|entry| entry.main_class == "sample.launch.LaunchProbe")
        .collect::<Vec<_>>();
    ensure!(probes.len() == 2, "Expected both module entry points");
    for (module, version) in [("application", "17"), ("library", "21")] {
        let directory = root.join(module);
        let source = directory.join(PROBE);
        let entry = probes
            .iter()
            .find(|entry| entry.path == source)
            .with_context(|| format!("Missing {module} entry point"))?;
        let mut launch = project
            .update(cx, |project, cx| {
                project.java_main_in_file(tree, source.clone(), cx)
            })
            .await?
            .context("Missing editor launch")?;
        ensure!(
            launch.config["mainClass"] == entry.main_class
                && launch.config["projectName"] == entry.module
                && launch.config["moduleDirectory"] == module
        );
        launch.config["stopOnEntry"] = json!(true);
        launch.config["vmArgs"] = json!([
            "-Djava.awt.headless=true",
            "-XX:ActiveProcessorCount=2",
            format!("-Duser.home={}", paths::home_dir().display()),
            format!("-Djava.io.tmpdir={}", std::env::temp_dir().display())
        ]);
        launch.config["env"] = json!({"LUMA_JAVA_FIXTURE_TARGET":module});
        ensure!(is_application(&launch) && validate_scenario(&launch)?.is_none());
        let expected = ExpectedStop::Probe {
            directory: &directory,
            version,
        };
        run_session(project, tree, launch, expected, cx)
            .await
            .with_context(|| format!("Debug {module} on JDK {version}"))?;
        println!("Verified DAP {module}/{PROBE}:26, class origin and JDK {version}");
    }
    Ok(())
}

async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T09_REAL").context("Missing explicit T09 fixture")?);
    let (project, tree_id, server) = isolated_project(&folder, cx).await?;
    let result = exercise_sessions(project, tree_id, folder.join("reactor"), cx).await;
    if let Some(task) = server.shutdown() {
        task.await.context("Failed to stop test JDT LS")?;
    }
    result
}

async fn exercise_sessions(
    project: Entity<Project>,
    tree_id: WorktreeId,
    root: PathBuf,
    cx: &mut TestAppContext,
) -> Result<()> {
    let store = project.read_with(cx, |project, _| project.dap_store());
    let catalog = project
        .update(cx, |project, cx| project.java_catalog(tree_id, cx))
        .await?;
    ensure!(
        catalog.warnings.is_empty(),
        "JDT discovery failed: {:?}",
        catalog.warnings
    );
    println!(
        "Imported {} applications, {} test classes",
        catalog.applications.len(),
        catalog.classes.len()
    );
    assert_eq!(catalog.applications.len(), 1);
    assert_eq!(catalog.classes.len(), 2);
    for class in &catalog.classes {
        let methods = cx.update(|cx| catalog.methods(class, cx)).await?;
        assert!(methods.iter().any(|method| method.name == "contextLoads"));
        println!("{} {}#contextLoads", class.engine, class.class);
    }
    let main = catalog.applications.first().context("Missing main class")?;
    let config = json!({
        "request":"launch",
        "projectName":main.module,
        "mainClass":main.main_class,
        "args":["--server.address=127.0.0.1","--server.port=0"],
        "vmArgs":["-Djava.awt.headless=true","-XX:ActiveProcessorCount=3"],
        "stopOnEntry":true
    });
    run_session(
        &project,
        tree_id,
        scenario("Boot".into(), config),
        ExpectedStop::Boot,
        cx,
    )
    .await?;
    println!("Unexpected DAP disconnect ended the Boot session");

    let maven = project.update(cx, |project, cx| project.maven(cx));
    let start = Instant::now();
    while maven.read_with(cx, |store, _| store.get(&root).is_none()) {
        ensure!(start.elapsed() < Duration::from_secs(10), "Missing reactor");
        tick(cx).await;
    }
    maven.update(cx, |store, cx| store.sync(&root, cx));
    while maven.read_with(cx, |store, _| store.running().is_some()) {
        ensure!(start.elapsed() < Duration::from_secs(60), "Maven timed out");
        tick(cx).await;
    }
    let status = maven.read_with(cx, |store, _| {
        store.get(&root).map(|entry| entry.status.clone())
    });
    ensure!(status == Some(MavenStatus::Ready), "Maven sync: {status:?}");
    // Maven publishes annotation processing roots after the initial JDT import.
    // A new test selection must be made against that model, not the pre-sync catalog.
    let version = project.read_with(cx, |project, _| project.java_semantic_state(tree_id, None));
    println!(
        "Before Maven: {:?}, after sync: {version:?}",
        catalog.binding.version
    );
    if version != JavaSemanticState::Ready(catalog.binding.version) {
        ensure!(
            !cx.update(|cx| catalog.is_current(cx)),
            "Pre-sync catalog remained runnable"
        );
    }
    let synchronized = project
        .update(cx, |project, cx| project.java_catalog(tree_id, cx))
        .await?;
    ensure!(
        synchronized.warnings.is_empty(),
        "Incomplete post-sync catalog"
    );
    assert_eq!(synchronized.applications, catalog.applications);
    assert_eq!(synchronized.classes, catalog.classes);
    let catalog = synchronized;
    let class = catalog
        .classes
        .iter()
        .find(|class| class.class.ends_with(".MyServiceTest"))
        .context("Missing library test")?;
    let source = project
        .update(cx, |project, cx| project.open_local_buffer(&class.path, cx))
        .await?;
    let position = source.read_with(cx, |source, _| source.anchor_after(text::Point::new(18, 0)));
    let breaks = store.read_with(cx, |store, _| store.breakpoint_store().clone());
    breaks.update(cx, |breaks, cx| {
        breaks.toggle_breakpoint(
            source,
            BreakpointWithPosition {
                position,
                bp: Breakpoint::new_standard(),
            },
            BreakpointEditAction::Toggle,
            cx,
        );
    });
    let selection = TestSpec {
        scope: TestScope::Method,
        names: vec![format!("{}#contextLoads", class.class)],
        integration: false,
    };
    cancel_before_attach(&catalog, class, selection.clone(), cx).await?;
    ensure!(
        maven.read_with(cx, |store, _| store.running().is_none()
            && store
                .get(&root)
                .is_some_and(|entry| entry.status == MavenStatus::Cancelled)),
        "Maven still running after the session owner left"
    );
    let config = json!({
        "request":"launch",
        "projectName":class.module,
        "test":selection
    });
    run_session(
        &project,
        tree_id,
        scenario("JUnit".into(), config),
        ExpectedStop::Test,
        cx,
    )
    .await?;
    let start = Instant::now();
    loop {
        let state = project.read_with(cx, |project, _| project.java_tests().clone());
        match state {
            TestState::Finished(result) => {
                let case = result.report.cases.first().context("No Surefire result")?;
                ensure!(
                    result.module == class.module
                        && result.report.success
                        && result.report.cases.len() == 1
                        && case.status == TestStatus::Passed
                        && case.class == class.class
                        && case.name == "contextLoads"
                        && result.locations.first().is_some_and(|entry| entry
                            .as_ref()
                            .is_some_and(|(path, _)| path == &class.path)),
                    "Wrong result or source"
                );
                println!("Surefire reported one passed library method and the matching source");
                break;
            }
            TestState::Running { .. } => ensure!(
                start.elapsed() < Duration::from_secs(30),
                "Test result timed out"
            ),
            TestState::Failed { message, .. } => anyhow::bail!("Test failed: {message}"),
            TestState::Idle => anyhow::bail!("JUnit did not run"),
        }
        tick(cx).await;
    }
    Ok(())
}

async fn cancel_before_attach(
    catalog: &JavaCatalog,
    class: &TestClass,
    selection: TestSpec,
    cx: &mut TestAppContext,
) -> Result<()> {
    let fork = catalog
        .start(
            class.module.clone(),
            selection,
            "JUnit".into(),
            true,
            &mut cx.to_async(),
        )
        .await?
        .context("Missing suspended test")?;
    let start = Instant::now();
    let port = loop {
        if let Ok((_, port)) = fork.ready.try_recv() {
            break port;
        }
        ensure!(
            !fork.ready.is_closed() && start.elapsed() < Duration::from_secs(40),
            "Surefire did not suspend"
        );
        tick(cx).await;
    };
    // Closing during preparation drops this owner before Session has a DAP client.
    let reaped = fork.reaped.clone();
    drop(fork);
    let start = Instant::now();
    while !reaped.is_closed() {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "Suspended test leaked"
        );
        tick(cx).await;
    }
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .context("Cancelled fork still owns the debugger port")?;
    drop(listener);
    println!("Cancelled before DAP attach, suspended Surefire fork released its listener");
    Ok(())
}

// Keep GPUI's deterministic clock in step with the independently running JVM.
async fn tick(cx: &TestAppContext) {
    let interval = Duration::from_millis(100);
    smol::unblock(move || std::thread::sleep(interval)).await;
    cx.executor().advance_clock(interval);
}

#[derive(Clone, Copy)]
enum ExpectedStop<'a> {
    Boot,
    Test,
    Journey,
    Breakpoints,
    Probe {
        directory: &'a Path,
        version: &'static str,
    },
}

async fn run_session(
    project: &Entity<Project>,
    tree_id: WorktreeId,
    launch: DebugScenario,
    expected: ExpectedStop<'_>,
    cx: &mut TestAppContext,
) -> Result<()> {
    use futures::FutureExt as _;
    let (tree, store) = project.read_with(cx, |project, cx| {
        (project.worktree_for_id(tree_id, cx), project.dap_store())
    });
    let tree = tree.context("Closed worktree")?;
    let mut binary = dap::adapters::DebugAdapterBinary {
        command: None,
        arguments: Vec::new(),
        envs: Default::default(),
        cwd: None,
        connection: None,
        request_args: dap::StartDebuggingRequestArguments {
            configuration: launch.config.clone(),
            request: dap::StartDebuggingRequestArgumentsRequest::Launch,
        },
    };
    let java = {
        let mut context = cx.to_async();
        let begin = prepare(
            project.clone(),
            tree_id,
            launch.label.to_string(),
            &mut binary,
            None,
            &mut context,
        )
        .fuse();
        futures::pin_mut!(begin);
        let start = Instant::now();
        loop {
            futures::select_biased! {
                session=begin=>break session?,
                _=tick(cx).fuse()=>ensure!(start.elapsed() < Duration::from_secs(60), "Java preparation timed out"),
            }
        }
    };
    if matches!(expected, ExpectedStop::Test) {
        ensure!(
            binary.request_args.configuration["request"] == "attach",
            "Expected a suspended fork"
        );
    } else {
        println!(
            "Prepared authenticated Java session with {} runtime entries",
            binary.request_args.configuration["classPaths"]
                .as_array()
                .context("classpath")?
                .len()
        );
    }
    let session = store.update(cx, |store, cx| {
        store.new_session(
            Some(launch.label.clone()),
            dap::JAVA_JDT.into(),
            task::TaskContext::default().into(),
            None,
            SessionQuirks::default(),
            cx,
        )
    });
    let (stopped, thread) = async_channel::bounded(1);
    let _subscription = cx.update(|cx| {
        cx.subscribe(&session, move |_, event: &SessionEvent, _| {
            if let SessionEvent::Stopped(Some(id)) = event
                && stopped.try_send(*id).is_err()
            {
                log::debug!("Additional Java stop");
            }
        })
    });
    let started = session
        .update(cx, |session, cx| {
            session.java_session = Some(java);
            session.boot(binary, tree, store.downgrade(), cx)
        })
        .await;
    let result = match started {
        Ok(()) => validate_stop(&session, expected, thread, cx).await,
        Err(error) => Err(error),
    };
    session.update(cx, |session, cx| session.shutdown(cx)).await;
    result
}

async fn validate_stop(
    session: &Entity<Session>,
    expected: ExpectedStop<'_>,
    stops: async_channel::Receiver<ThreadId>,
    cx: &mut TestAppContext,
) -> Result<()> {
    let deadline = Instant::now();
    while !session.read_with(cx, |session, _| session.any_stopped_thread()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(20)
                && !session.read_with(cx, |session, _| session.is_terminated()),
            "Java did not stop at the expected line"
        );
        tick(cx).await;
    }
    let client = session
        .read_with(cx, |session, _| session.adapter_client())
        .context("DAP client")?;
    let threads = client.request::<Threads>(json!({})).await?;
    // JDI labels may include the thread group and JVM state. Use the stopped
    // event's identity, just as the debugger's threads view does.
    let id = stops.try_recv().context("Stopped Java thread ID")?;
    let thread = threads["threads"]
        .as_array()
        .context("threads")?
        .iter()
        .find(|thread| thread["id"] == id.0)
        .context("Stopped thread was absent from DAP threads")?;
    let stack = client
        .request::<Stack>(json!({"threadId":thread["id"],"startFrame":0,"levels":20}))
        .await?;
    let frame = &stack["stackFrames"][0];
    let (method, line, version) = match expected {
        ExpectedStop::Test => ("MyServiceTest.contextLoads", 19, "17"),
        ExpectedStop::Boot => ("DemoApplication.main", 25, "17"),
        ExpectedStop::Journey => ("DebugJourney.main", 24, "17"),
        ExpectedStop::Breakpoints => ("BreakpointJourney.main", 22, "17"),
        ExpectedStop::Probe { directory, version } => {
            let path = frame["source"]["path"]
                .as_str()
                .context("Missing DAP source")?;
            let source = crate::java_project::parse_java_uri(path)
                .and_then(|uri| uri.to_file_path().ok())
                .unwrap_or_else(|| PathBuf::from(path));
            ensure!(
                source == directory.join(PROBE),
                "DAP returned the wrong module's source"
            );
            ("LaunchProbe.main", 26, version)
        }
    };
    ensure!(
        frame["name"]
            .as_str()
            .is_some_and(|name| name.contains(method))
            && frame["line"] == line,
        "Unexpected frame for {method}"
    );
    let scopes = client
        .request::<Scopes>(json!({"frameId":frame["id"]}))
        .await?;
    ensure!(
        !scopes["scopes"].as_array().context("scopes")?.is_empty(),
        "No scopes"
    );
    let result = client.request::<Evaluate>(json!({
        "expression":"System.getProperty(\"java.version\")","context":"watch","frameId":frame["id"]
    })).await?;
    ensure!(
        result["result"]
            .as_str()
            .is_some_and(|value| value.trim_matches('"').starts_with(&format!("{version}."))),
        "Unexpected launch JDK"
    );
    println!("Stopped at {method}:{line}, local scopes and JDK {version} evaluation passed");
    match expected {
        ExpectedStop::Journey => journey::select_and_continue(session, id, &stops, cx).await?,
        ExpectedStop::Breakpoints => {
            journey::check_breakpoint_stops(session, id, &stops, cx).await?
        }
        ExpectedStop::Boot => {
            // Lose the transport while paused. No terminate event or explicit stop.
            client.kill();
        }
        ExpectedStop::Test | ExpectedStop::Probe { .. } => {
            ensure!(
                session.read_with(cx, |session, _| session.is_attached())
                    == matches!(expected, ExpectedStop::Test),
                "Incorrect Java launch/attach mode"
            );
            session.update(cx, |session, cx| session.continue_program(id, cx));
        }
    }
    let deadline = Instant::now();
    while !session.read_with(cx, |session, _| session.is_terminated()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(20),
            "DAP session did not end"
        );
        tick(cx).await;
    }
    if matches!(expected, ExpectedStop::Journey) {
        journey::check_output(session, cx).await?;
    } else if matches!(expected, ExpectedStop::Breakpoints) {
        ensure!(stops.is_empty(), "Unexpected additional Java stop");
        journey::check_breakpoint_exit(session, cx).await?;
    }
    if let ExpectedStop::Probe { directory, version } = expected {
        let module = directory
            .file_name()
            .and_then(|name| name.to_str())
            .context("module")?;
        let lines = [
            format!("origin=file:{}/target/classes/", directory.display()),
            format!("cwd={}", directory.display()),
            format!("target={module}"),
            format!("jdk={version}"),
        ];
        // Process exit and stdout are delivered by separate executor tasks.
        let deadline = Instant::now();
        loop {
            let output = session.read_with(cx, |session, _| {
                session
                    .output(Default::default())
                    .0
                    .map(|event| event.output.as_str())
                    .collect::<String>()
            });
            let Some(missing) = lines
                .iter()
                .find(|expected| !output.lines().any(|line| line == expected.as_str()))
            else {
                break;
            };
            ensure!(
                deadline.elapsed() < Duration::from_secs(5),
                "Missing debuggee output: {missing}"
            );
            tick(cx).await;
        }
    }
    Ok(())
}
