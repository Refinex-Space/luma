use super::*;
use crate::trusted_worktrees::PathTrust;
use gpui::TestAppContext;
use std::{
    net::{Ipv4Addr, TcpListener},
    time::Instant,
};

#[gpui::test]
#[ignore = "Requires isolated Spring Guides reactor, JDT LS, Spring Tools and Java Debug Server"]
async fn real_dashboard(cx: &mut TestAppContext) {
    check(cx).await.expect("T10 dashboard");
}

async fn tick(cx: &TestAppContext) {
    // The Spring and Java processes run on real time, outside the test dispatcher.
    let interval = Duration::from_millis(100);
    smol::unblock(move || std::thread::sleep(interval)).await;
    cx.executor().advance_clock(interval);
}

async fn wait(
    dashboard: &Entity<SpringDashboard>,
    key: &BootKey,
    cx: &TestAppContext,
    condition: impl Fn(&BootApp) -> bool,
) -> Result<BootApp> {
    let start = Instant::now();
    loop {
        let app = dashboard
            .read_with(cx, |dashboard, cx| {
                dashboard.apps(cx).into_iter().find(|app| &app.key == key)
            })
            .context("Application disappeared")?;
        if condition(&app) {
            return Ok(app);
        }
        if matches!(app.state, BootState::Failed | BootState::Exited(_))
            || start.elapsed() > Duration::from_secs(40)
        {
            let lines = dashboard.read_with(cx, |dashboard, _| dashboard.logs(key).len());
            anyhow::bail!(
                "{} state {:?}, {:?}, {} log lines, health {:?}",
                key.name,
                app.state,
                app.message,
                lines,
                app.health
            );
        }
        tick(cx).await;
    }
}

fn live(app: &BootApp) -> bool {
    app.state == BootState::Running && app.pid.is_some() && app.ports.len() == 1
}

async fn verify_http(port: u16, expected: &str) -> Result<()> {
    use std::io::{Read as _, Write as _};
    let data = smol::unblock(move || {
        let mut stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(6)))?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let mut text = String::new();
        stream.take(16384).read_to_string(&mut text)?;
        anyhow::Ok(text)
    })
    .await?;
    ensure!(
        data.starts_with("HTTP/1.1 200") && data.contains(expected),
        "Service responded with the wrong environment"
    );
    Ok(())
}

async fn check(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T10_REAL").context("Missing isolated case")?);
    ensure!(
        paths::home_dir() == &folder.join("home") && paths::config_dir().starts_with(&folder),
        "Expected isolated HOME"
    );
    let spec: serde_json::Value =
        serde_json::from_slice(&std::fs::read(folder.join("setup.json"))?)?;
    let (project, tree, server) =
        crate::debugger::java::integration::isolated_project(&folder, cx).await?;
    let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
    let start = Instant::now();
    let key = loop {
        if let Some(app) = dashboard.read_with(cx, |dashboard, cx| {
            (!dashboard.loading())
                .then(|| dashboard.apps(cx))
                .and_then(|apps| apps.into_iter().next())
        }) {
            break app.key;
        }
        if start.elapsed() > Duration::from_secs(32) {
            let status = project.read_with(cx, |project, _| {
                project.spring_project(tree).map(|slot| {
                    (
                        slot.status.clone(),
                        slot.modules.len(),
                        slot.main_classes.len(),
                        slot.index.as_ref().map(|index| index.beans.len()),
                    )
                })
            });
            anyhow::bail!("Missing Spring entry point: {status:?}");
        }
        tick(cx).await;
    };
    ensure!(
        key.main == "com.example.multimodule.application.DemoApplication",
        "Wrong Spring entry point"
    );
    println!(
        "Real JDT and Spring Tools discovered {} in {}",
        key.main, key.module
    );
    let first = BootConfig {
        profiles: vec!["blue".into()],
        env: BTreeMap::from([("SERVICE_MESSAGE".into(), "blue-response".into())]),
        args: vec![
            "--server.address=127.0.0.1".into(),
            "--spring.application.name=orders".into(),
        ],
        vm_args: vec!["-Xmx256m".into(), "-Djava.awt.headless=true".into()],
        cwd: Some("application".into()),
        port: Some(0),
        ..Default::default()
    };
    let second = BootConfig {
        jdk: Some(PathBuf::from(
            spec["springJdk"].as_str().context("Missing second JDK")?,
        )),
        profiles: vec!["green".into()],
        env: BTreeMap::from([("SERVICE_MESSAGE".into(), "green-response".into())]),
        cwd: Some(".".into()),
        ..first.clone()
    };
    let other = dashboard
        .update(cx, |dashboard, cx| {
            dashboard.save(&key, "green".into(), second.clone(), cx)
        })
        .await?;
    let root = folder.join("reactor");
    let persisted = config::load(&storage(), tree, &root, std::slice::from_ref(&root))?;
    ensure!(
        persisted
            .entries
            .get(&other)
            .context("Missing persisted configuration")?
            .env
            .values()
            .all(String::is_empty)
            && persisted
                .required
                .get(&other)
                .is_some_and(|names| names == &["SERVICE_MESSAGE"]),
        "Environment value persisted"
    );
    let result = if spec["tools"] == true {
        launchers(&project, &dashboard, &key, &first, &second, &root, cx).await
    } else {
        exercise(
            &dashboard,
            &key,
            &other,
            &first,
            &second,
            spec["actuator"] == true,
            cx,
        )
        .await
    };
    let jobs = dashboard.update(cx, |dashboard, cx| {
        let jobs = dashboard
            .runs
            .values()
            .map(|run| run.reaped.clone())
            .collect::<Vec<_>>();
        dashboard.stop(&key, cx);
        dashboard.stop(&other, cx);
        jobs
    });
    let deadline = Instant::now();
    while jobs.iter().any(|job| !job.is_closed()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(12),
            "Service did not exit"
        );
        tick(cx).await;
    }
    if result.is_ok() {
        dashboard.update(cx, |dashboard, cx| {
            dashboard.start(&key, first.clone(), false, cx)
        })?;
        wait(&dashboard, &key, cx, live).await?;
    }
    let before_revoke = dashboard.read_with(cx, |dashboard, _| {
        dashboard.runs.get(&key).map(|run| run.reaped.clone())
    });
    let (store, trust) = project.read_with(cx, |project, cx| {
        (
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
        )
    });
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        dashboard
            .update(cx, |dashboard, cx| dashboard.start(&key, first, false, cx))
            .is_err(),
        "Untrusted launch"
    );
    let deadline = Instant::now();
    while before_revoke.as_ref().is_some_and(|job| !job.is_closed()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(12),
            "Live application survived revocation"
        );
        tick(cx).await;
    }
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.context("JDT did not shut down")?;
    }
    println!("Revoked trust, denied relaunch and closed the servers");
    result
}

async fn exercise(
    dashboard: &Entity<SpringDashboard>,
    key: &BootKey,
    other: &BootKey,
    first: &BootConfig,
    second: &BootConfig,
    actuator: bool,
    cx: &mut TestAppContext,
) -> Result<()> {
    dashboard.update(cx, |dashboard, cx| {
        dashboard.start(key, first.clone(), false, cx)
    })?;
    dashboard.update(cx, |dashboard, cx| {
        dashboard.start(other, second.clone(), false, cx)
    })?;
    let blue = wait(dashboard, key, cx, live).await?;
    let green = wait(dashboard, other, cx, live).await?;
    let first_port = *blue.ports.first().context("No first port")?;
    let second_port = *green.ports.first().context("No second port")?;
    ensure!(
        blue.pid != green.pid && first_port != second_port && green.health == Health::Unchecked,
        "Expected independent launches"
    );
    verify_http(first_port, "blue-response").await?;
    verify_http(second_port, "green-response").await?;
    for (service, profile, version) in [(key, "blue", "17."), (other, "green", "21.")] {
        dashboard.read_with(cx, |dashboard, _| {
            let lines = dashboard.logs(service);
            ensure!(
                lines.iter().any(|line| line.contains(profile))
                    && lines.iter().any(|line| line.contains(version)),
                "Wrong Spring profile or JDK for {profile}"
            );
            ensure!(
                !lines.iter().any(|line| line.contains("-response")),
                "Environment leaked to logs"
            );
            anyhow::Ok(())
        })?;
    }
    println!(
        "Parallel JDK 17 blue and JDK 21 green, distinct PIDs and ports, both HTTP responses and profiles matched"
    );
    ensure!(
        dashboard
            .update(cx, |dashboard, cx| dashboard.check_health(
                key,
                second_port,
                cx
            ))
            .is_err(),
        "Accepted foreign port"
    );
    dashboard.update(cx, |dashboard, cx| {
        dashboard.check_health(key, first_port, cx)
    })?;
    let health = wait(dashboard, key, cx, |app| app.health != Health::Checking)
        .await?
        .health;
    let expected = if actuator {
        Health::Available("UP".into())
    } else {
        Health::Unavailable
    };
    ensure!(health == expected, "Unexpected Actuator status: {health:?}");
    println!("Explicit Actuator check {health:?}, cross-service port rejected");
    dashboard.update(cx, |dashboard, cx| dashboard.stop(key, cx));
    wait(dashboard, key, cx, |app| app.state == BootState::Stopped).await?;
    verify_http(second_port, "green-response").await?;
    dashboard.update(cx, |dashboard, cx| {
        dashboard.start(
            key,
            BootConfig {
                port: Some(second_port),
                ..first.clone()
            },
            false,
            cx,
        )
    })?;
    let conflict = wait(dashboard, key, cx, |app| app.state == BootState::Failed).await?;
    ensure!(
        conflict
            .message
            .is_some_and(|message| message.contains("already in use")),
        "Missing port conflict"
    );
    verify_http(second_port, "green-response").await?;
    println!("Port conflict preserved the other service");
    let mut invalid = first.clone();
    invalid
        .args
        .push("--spring.main.web-application-type=invalid".into());
    dashboard.update(cx, |dashboard, cx| dashboard.start(key, invalid, false, cx))?;
    wait(
        dashboard,
        key,
        cx,
        |app| matches!(app.state,BootState::Exited(code) if code!=0),
    )
    .await?;
    let debug = dashboard
        .update(cx, |dashboard, cx| {
            dashboard.start(key, first.clone(), true, cx)
        })?
        .context("Missing debug session")?;
    let relaunched = wait(dashboard, key, cx, live).await?;
    verify_http(
        *relaunched.ports.first().context("Missing debug port")?,
        "blue-response",
    )
    .await?;
    ensure!(
        debug.read_with(cx, |session, _| session.adapter_client().is_some()
            && !session.is_terminated()),
        "Debugger disconnected"
    );
    ensure!(
        relaunched.debug && relaunched.generation > blue.generation && relaunched.config == *first,
        "Debug configuration drift"
    );
    println!(
        "Recovered after nonzero exit, authenticated Java debug reused the run configuration and HTTP response"
    );
    debug
        .update(cx, |session, cx| session.shutdown(cx))
        .detach();
    wait(dashboard, key, cx, |app| app.state == BootState::Stopped).await?;
    verify_http(second_port, "green-response").await?;
    dashboard.update(cx, |dashboard, cx| dashboard.stop(other, cx));
    wait(dashboard, other, cx, |app| app.state == BootState::Stopped).await?;
    for port in [first_port, second_port] {
        ensure!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok(),
            "Leaked listener"
        );
    }
    println!("Debug stop and explicit stop released listeners");
    Ok(())
}

async fn launchers(
    project: &Entity<Project>,
    dashboard: &Entity<SpringDashboard>,
    key: &BootKey,
    first: &BootConfig,
    second: &BootConfig,
    root: &std::path::Path,
    cx: &mut TestAppContext,
) -> Result<()> {
    use crate::maven::MavenStatus;
    let maven = project.update(cx, |project, cx| project.maven(cx));
    let deadline = Instant::now();
    while maven.read_with(cx, |maven, _| maven.get(root).is_none()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(15),
            "Maven reactor not discovered"
        );
        tick(cx).await;
    }
    maven.update(cx, |maven, cx| maven.sync(root, cx));
    while maven.read_with(cx, |maven, _| maven.running().is_some()) {
        ensure!(
            deadline.elapsed() < Duration::from_secs(65),
            "Maven sync timed out"
        );
        tick(cx).await;
    }
    let status = maven.read_with(cx, |maven, _| {
        maven.get(root).map(|item| item.status.clone())
    });
    ensure!(
        status == Some(MavenStatus::Ready),
        "Maven import {status:?}"
    );
    for debug in [false, true] {
        let session = dashboard.update(cx, |dashboard, cx| {
            dashboard.start(
                key,
                BootConfig {
                    mode: BootMode::Maven,
                    ..first.clone()
                },
                debug,
                cx,
            )
        })?;
        let app = wait(dashboard, key, cx, live).await?;
        ensure!(
            session.is_some() == debug
                && session.is_none_or(|session| session
                    .read_with(cx, |session, _| session.adapter_client().is_some()
                        && !session.is_terminated())),
            "Unexpected Maven debug session"
        );
        let port = *app.ports.first().context("Maven app port")?;
        verify_http(port, "blue-response").await?;
        dashboard.update(cx, |dashboard, cx| dashboard.stop(key, cx));
        wait(dashboard, key, cx, |app| app.state == BootState::Stopped).await?;
        ensure!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok(),
            "Maven listener remained"
        );
        println!(
            "Rust dashboard Maven Wrapper JDK 17 debug={debug}: owned application, HTTP and shutdown passed"
        );
    }
    let gradle = root.parent().context("Missing Gradle fixture")?.join("gw");
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(&gradle, true, cx)
        })
        .await?;
    let tree = worktree.read_with(cx, |tree, _| tree.id());
    let store = project.read_with(cx, |project, _| project.worktree_store());
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                )
            })
    });
    let module = gradle.join("application");
    let builder = project.update(cx, |project, cx| {
        build::Builder::new(project, tree, &module, BootMode::Gradle, cx)
    })?;
    let marker = format!("-Dluma.boot.run={:032x}", rand::random::<u128>());
    let launch = Launch {
        root: gradle.clone(),
        module,
        main: key.main.clone(),
        cwd: gradle.join("working dir"),
        java: second
            .jdk
            .as_ref()
            .context("Gradle app JDK")?
            .join("bin/java"),
        env: second.env.clone(),
        vm_args: vec!["-Dspring.profiles.active=green".into(), marker.clone()],
        args: vec![
            "--server.address=127.0.0.1".into(),
            "--server.port=0".into(),
        ],
    };
    let prepared = builder.command(&launch, None).await?;
    let (cancel, stop) = async_channel::bounded(1);
    let (output, messages) = async_channel::bounded(128);
    let executor = cx.executor();
    let task = executor.spawn(process::run(
        prepared,
        launch,
        marker,
        None,
        stop,
        output,
        executor.clone(),
    ));
    let start = Instant::now();
    let mut port = None;
    while !messages.is_closed() {
        while let Ok(event) = messages.try_recv() {
            if let process::Update::Observed(identity, _, ports) = event
                && let Some(actual) = ports.first()
                && port.is_none()
            {
                ensure!(
                    identity.separate_group(),
                    "Expected a separate Gradle daemon"
                );
                port = Some(*actual);
                let http = verify_http(*actual, "green-response").await;
                cancel.close();
                http?;
            }
        }
        if start.elapsed() > Duration::from_secs(55) {
            cancel.close();
        }
        ensure!(
            start.elapsed() < Duration::from_secs(68),
            "Gradle launch did not finish"
        );
        tick(cx).await;
    }
    let outcome = task.await?;
    ensure!(
        outcome.is_none(),
        "Gradle launcher exited before the test stopped it: {outcome:?}"
    );
    let port = port.context("Gradle did not publish a verified application JVM")?;
    ensure!(
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok(),
        "Gradle listener remained"
    );
    println!(
        "Rust Gradle Wrapper JDK 17 to 21: verified a separate daemon, application HTTP and cleanup"
    );
    Ok(())
}
