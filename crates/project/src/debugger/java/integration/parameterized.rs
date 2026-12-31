use super::*;
use crate::maven::test_run::TestOutcome;

const SOURCE: &str = "library/src/test/java/sample/invoice/InvoiceTest.java";
const INVOICE: &str = "sample.invoice.InvoiceTest";

#[gpui::test]
#[ignore = "Requires a private Spring Guides reactor with offline Maven, JDT LS and Java test tools"]
async fn real_java_test_invocation_retry(cx: &mut TestAppContext) {
    exercise(cx).await.expect("JUnit invocation retry");
}

async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T21_JUNIT").context("Missing isolated workspace")?);
    let root = folder.join("reactor");
    let file = root.join(SOURCE);
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t21-invoices-"))
            && std::env::current_dir()? == folder
            && paths::home_dir() == &folder.join("home")
            && std::env::temp_dir() == folder.join("tmp")
            && file.canonicalize()? == file
            && std::fs::read(&file)? == include_bytes!("../fixtures/tests/InvoiceTest.java"),
        "Use the verified invoice sample in a temporary workspace"
    );
    let (project, tree, server) = isolated_project(&folder, cx).await?;
    let result = run(&project, tree, &root, cx).await;
    if let Some(task) = server.shutdown() {
        task.await.context("JDT shutdown")?;
    }
    result
}

async fn finish(project: &Entity<Project>, cx: &mut TestAppContext) -> Result<Arc<JavaTestResult>> {
    let start = Instant::now();
    loop {
        match project.read_with(cx, |project, _| project.java_tests().clone()) {
            TestState::Running { .. } => ensure!(
                start.elapsed() < Duration::from_secs(60),
                "Java test timed out"
            ),
            TestState::Finished(result) => {
                ensure!(
                    project.read_with(cx, |project, cx| result.is_current(project, cx)),
                    "Stale test run"
                );
                return Ok(result);
            }
            TestState::Failed { message, .. } => anyhow::bail!("Java test failed: {message}"),
            TestState::Idle => anyhow::bail!("Missing test run"),
        }
        tick(cx).await;
    }
}

async fn run(
    project: &Entity<Project>,
    tree: WorktreeId,
    root: &Path,
    cx: &mut TestAppContext,
) -> Result<()> {
    let maven = project.update(cx, |project, cx| project.maven(cx));
    let start = Instant::now();
    while maven.read_with(cx, |store, _| store.get(root).is_none()) {
        ensure!(start.elapsed() < Duration::from_secs(10), "Missing reactor");
        tick(cx).await;
    }
    maven.update(cx, |store, cx| store.sync(root, cx));
    while maven.read_with(cx, |store, _| store.running().is_some()) {
        ensure!(
            start.elapsed() < Duration::from_secs(60),
            "Maven sync timed out"
        );
        tick(cx).await;
    }
    let status = maven.read_with(cx, |store, _| {
        store.get(root).map(|entry| entry.status.clone())
    });
    ensure!(status == Some(MavenStatus::Ready), "Maven sync: {status:?}");
    let catalog = project
        .update(cx, |project, cx| project.java_catalog(tree, cx))
        .await?;
    let class = catalog
        .classes
        .iter()
        .find(|entry| entry.class == INVOICE && entry.path == root.join(SOURCE))
        .context("Missing test class")?;
    ensure!(
        class.module == "library-complete" && class.engine == "JUnit 5",
        "Unexpected module or engine: {} {}",
        class.module,
        class.engine
    );
    let methods = cx.update(|cx| catalog.methods(class, cx)).await?;
    ensure!(
        methods.iter().any(|method| method.name == "submit"),
        "Missing parameterized method"
    );
    let select = |method: &str, cx: &mut App| {
        catalog.run(
            class.module.clone(),
            TestSpec {
                scope: TestScope::Method,
                names: vec![format!("{INVOICE}#{method}")],
                integration: false,
            },
            "Invoices".into(),
            cx,
        )
    };
    cx.update(|cx| select("submit", cx)).await?;
    let original = finish(project, cx).await?;
    let target = root.join("library/target");
    ensure!(target.canonicalize()? == target);
    let records = target.join("luma-invocations.txt");
    ensure!(records.canonicalize()? == records);
    let calls = || std::fs::read_to_string(&records);
    ensure!(
        calls()? == "17@17\n42@17\n64@17\n",
        "Unexpected original invocations"
    );
    ensure!(
        original.report.outcome() == TestOutcome::Failed
            && original.report.cases.len() == 3
            && !original.report.is_invocation_run()
    );
    ensure!(
        original.report.failed_invocation_count() == Some(1),
        "Could not identify the single failed invocation"
    );
    ensure!(
        original.locations.get(1) == Some(&Some((class.path.clone(), 47))),
        "Missing failure source"
    );
    ensure!(
        maven.read_with(cx, |store, _| store
            .get(root)
            .is_some_and(|reactor| reactor.status
                == MavenStatus::Tested(TestOutcome::Failed)
                && reactor.current_model().is_some())),
        "Failed test invalidated the synchronized module"
    );
    println!("Surefire ran 17,42,64 on JDK 17 and mapped the failure to InvoiceTest:47");

    let settings = cx.update(|cx| java_runtime::jdk_settings(cx));
    let mut changed = settings.clone();
    let setup: Value = serde_json::from_slice(&std::fs::read(
        root.parent().context("Fixture")?.join("setup.json"),
    )?)?;
    let other = setup["other"].as_str().context("Second JDK")?;
    let configuration = changed
        .projects
        .as_mut()
        .and_then(|projects| projects.get_mut(root.to_str()?))
        .context("Expected a project runtime")?;
    configuration.runs = Some([("Invoices".into(), other.into())].into());
    let replace = |settings, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| content.jdk = Some(settings));
            })
        });
    };
    replace(changed, cx);
    let refreshed = project
        .update(cx, |project, cx| project.java_catalog(tree, cx))
        .await?;
    let stale = !project.read_with(cx, |project, cx| original.is_current(project, cx));
    println!("Old JDK 17 result expired after selecting JDK 21 for Invoices: {stale}");
    ensure!(
        stale,
        "An old result remained current after the named JDK changed"
    );
    for scope in [TestRerun::Selection, TestRerun::Failed] {
        ensure!(
            cx.update(|cx| refreshed.rerun(original.clone(), scope, cx))
                .await
                .is_err()
        );
    }
    replace(settings, cx);
    ensure!(calls()? == "17@17\n42@17\n64@17\n");
    cx.update(|cx| catalog.rerun(original.clone(), TestRerun::Failed, cx))
        .await?;
    let failed = finish(project, cx).await?;
    ensure!(
        calls()? == "17@17\n42@17\n64@17\n42@17\n",
        "Reran more than one invocation"
    );
    ensure!(
        failed.report.outcome() == TestOutcome::Failed
            && failed.report.is_invocation_run()
            && failed.report.failed_invocation_count() == Some(1)
    );
    ensure!(
        failed.report.cases.len() == 1 && failed.locations.first() == original.locations.get(1)
    );
    ensure!(
        cx.update(|cx| catalog.rerun(original, TestRerun::Failed, cx))
            .await
            .is_err(),
        "Stale result remained runnable"
    );
    println!(
        "JUnit Platform repeated only 42, kept the failure location and rejected the stale result"
    );

    std::fs::File::create_new(target.join("luma-accept-42"))?;
    cx.update(|cx| catalog.rerun(failed, TestRerun::Failed, cx))
        .await?;
    let passed = finish(project, cx).await?;
    let expected = "17@17\n42@17\n64@17\n42@17\n42@17\n";
    ensure!(calls()? == expected);
    ensure!(
        passed.report.outcome() == TestOutcome::Passed
            && passed.report.is_invocation_run()
            && passed.failed_selection().is_none()
    );
    ensure!(
        passed.report.cases.len() == 1
            && passed
                .report
                .cases
                .first()
                .is_some_and(|case| case.name == "submit{int}[2]")
    );
    println!("JUnit Platform repeated only 42 again and passed a single invocation");

    cx.update(|cx| catalog.rerun(passed, TestRerun::Selection, cx))
        .await?;
    let repeated = finish(project, cx).await?;
    let expected = format!("{expected}17@17\n42@17\n64@17\n");
    ensure!(
        calls()? == expected
            && repeated.report.outcome() == TestOutcome::Passed
            && repeated.report.cases.len() == 3
            && !repeated.report.is_invocation_run()
    );
    println!("Explicit Maven rerun repeated the complete method on the original JDK");

    // Stop in the interval between Maven releasing the job and the final
    // JDT lookup resolving the source location for the results tree.
    let stopped = std::rc::Rc::new(std::cell::Cell::new(false));
    let stop = project.update(cx, |_, cx| {
        let stopped = stopped.clone();
        let root = root.to_owned();
        cx.observe(&maven, move |project, maven, cx| {
            let store = maven.read(cx);
            if !stopped.get()
                && store.running().is_none()
                && store.get(&root).is_some_and(|reactor| {
                    reactor.status == MavenStatus::Tested(TestOutcome::Passed)
                })
                && matches!(project.java_tests(), TestState::Running { .. })
            {
                stopped.set(true);
                project.cancel_java_tests(cx);
            }
        })
    });
    cx.update(|cx| catalog.rerun(repeated, TestRerun::Selection, cx))
        .await?;
    let mapped = finish(project, cx).await?;
    drop(stop);
    let expected = format!("{expected}17@17\n42@17\n64@17\n");
    ensure!(
        stopped.get() && calls()? == expected,
        "Missed the post-Maven mapping interval"
    );
    println!(
        "Stopped after Maven, published {:?}",
        mapped.report.outcome()
    );
    ensure!(
        mapped.report.outcome() == TestOutcome::Cancelled
            && mapped.report.cases.is_empty()
            && !mapped.report.success,
        "A late report survived cancellation"
    );
    cx.update(|cx| select("unavailable", cx)).await?;
    let skipped = finish(project, cx).await?;
    ensure!(
        skipped.report.outcome() == TestOutcome::AllSkipped
            && !skipped.report.success
            && skipped.failed_selection().is_none()
            && calls()? == expected
    );
    ensure!(
        maven.read_with(cx, |store, _| store
            .get(root)
            .is_some_and(|reactor| reactor.status
                == MavenStatus::Tested(TestOutcome::AllSkipped)
                && reactor.current_model().is_some())),
        "Skipped test invalidated the synchronized module"
    );
    println!("Disabled method reported all skipped, no additional calls");
    let source = project
        .update(cx, |project, cx| project.open_local_buffer(&class.path, cx))
        .await?;
    source.update(cx, |source, cx| source.edit([(0..0, " ")], None, cx));
    cx.run_until_parked();
    ensure!(
        !project.read_with(cx, |project, cx| skipped.is_current(project, cx)),
        "A stale result remained current"
    );
    ensure!(
        cx.update(|cx| catalog.rerun(skipped, TestRerun::Selection, cx))
            .await
            .is_err()
    );
    ensure!(calls()? == expected);
    println!("Local edit invalidated the result before another JVM started");
    Ok(())
}
