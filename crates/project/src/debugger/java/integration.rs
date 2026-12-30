pub(crate) use super::fixture::isolated_project;
use super::*;
use crate::{
    debugger::{
        breakpoint_store::{Breakpoint, BreakpointEditAction, BreakpointWithPosition},
        session::{Session, SessionEvent, SessionQuirks, ThreadId},
    },
    maven::{MavenStatus, test_run::TestStatus},
};
use gpui::TestAppContext;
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

#[gpui::test]
#[ignore = "requires the isolated T09, JDT LS, Java Debug Server and Spring Guides fixture"]
async fn real_boot_session(cx: &mut TestAppContext) {
    exercise(cx).await.expect("real Java Debug Server");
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
    run_session(&project, tree_id, "Boot", config, cx).await?;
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
    run_session(&project, tree_id, "JUnit", config, cx).await?;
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

async fn run_session(
    project: &Entity<Project>,
    tree_id: WorktreeId,
    label: &str,
    config: Value,
    cx: &mut TestAppContext,
) -> Result<()> {
    use futures::FutureExt as _;
    let (tree, store) = project.read_with(cx, |project, cx| {
        (project.worktree_for_id(tree_id, cx), project.dap_store())
    });
    let tree = tree.context("Closed worktree")?;
    let test = config.get("test").is_some();
    let mut binary = dap::adapters::DebugAdapterBinary {
        command: None,
        arguments: Vec::new(),
        envs: Default::default(),
        cwd: None,
        connection: None,
        request_args: dap::StartDebuggingRequestArguments {
            configuration: config,
            request: dap::StartDebuggingRequestArgumentsRequest::Launch,
        },
    };
    let session = store.update(cx, |store, cx| {
        store.new_session(
            Some(label.into()),
            dap::JAVA_JDT.into(),
            task::TaskContext::default().into(),
            None,
            SessionQuirks::default(),
            cx,
        )
    });
    let java = {
        let mut context = cx.to_async();
        let begin = prepare(
            project.clone(),
            tree_id,
            label.into(),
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
    if test {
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
        Ok(()) => validate_stop(&session, test, thread, cx).await,
        Err(error) => Err(error),
    };
    session.update(cx, |session, cx| session.shutdown(cx)).await;
    result
}

async fn validate_stop(
    session: &Entity<Session>,
    test: bool,
    thread: async_channel::Receiver<ThreadId>,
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
    let id = thread.try_recv().context("Stopped Java thread ID")?;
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
    let (method, line) = if test {
        ("MyServiceTest.contextLoads", 19)
    } else {
        ("DemoApplication.main", 25)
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
            .is_some_and(|version| version.contains("17.")),
        "Unexpected launch JDK"
    );
    println!("Stopped at {method}:{line}, local scopes and JDK 17 evaluation passed");
    if test {
        ensure!(
            session.read_with(cx, |session, _| session.is_attached()),
            "Not attached"
        );
        session.update(cx, |session, cx| session.continue_program(id, cx));
    } else {
        // Lose the transport while paused. No terminate event or explicit stop.
        client.kill();
    }
    let deadline = Instant::now();
    while !session.read_with(cx, |session, _| session.is_terminated()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(20),
            "DAP session did not end"
        );
        tick(cx).await;
    }
    Ok(())
}
