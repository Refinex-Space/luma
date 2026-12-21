use super::*;

#[test]
fn jdk_reader_source_and_release_limits() {
    assert!(matches!(kind(Path::new("Main.class")), Ok(Kind::Class)));
    assert!(kind(Path::new("application.properties")).is_err());
    assert!(kind(Path::new("sample.hprof.gz")).is_err());
    let cancel = AtomicBool::new(true);
    assert!(check(&cancel).is_err());
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "requires the T14 isolated JDT LS reactor, JDK 25 and locally generated binary samples"]
async fn offline_project(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T14_REAL").expect("Isolated fixture"));
    assert!(
        folder
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("luma-t14-inspect-"))
    );
    assert_eq!(paths::home_dir(), &folder.join("home"));
    let (project, tree, server) = crate::debugger::java::integration::isolated_project(&folder, cx)
        .await
        .expect("JDT LS import");
    let result = verify(&folder.join("reactor"), &project, tree, cx).await;
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.expect("JDT shutdown");
    }
    println!("Closed the isolated Java server");
    result.expect("JVM worktree checks");
}

#[cfg(target_os = "macos")]
fn inspect(
    project: &gpui::Entity<Project>,
    input: Input,
    release: Option<u16>,
    cx: &mut gpui::TestAppContext,
) -> Task<Result<Arc<Report>>> {
    project.update(cx, |project, cx| {
        project.inspect_jvm(input, release, Arc::default(), cx)
    })
}

#[cfg(target_os = "macos")]
async fn verify(
    root: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use crate::trusted_worktrees::PathTrust;
    use std::time::{Duration, Instant};
    let denied = project
        .update(cx, |p, cx| p.jvm_processes(false, Arc::default(), cx))
        .await;
    ensure!(denied.is_err(), "Discovery must require approval");
    let denied = project
        .update(cx, |p, cx| {
            p.collect_jvm(JvmTarget::synthetic(42), false, Arc::default(), cx)
        })
        .await;
    ensure!(denied.is_err(), "Collection must require approval");
    println!("Denied discovery and collection without executing either");
    let source = root.join("application/src/main/java/sample/BytecodeDemo.java");
    let output = root.join("application/target/classes/sample");
    let main = output.join("BytecodeDemo.class");
    let inner = output.join("BytecodeDemo$Inner.class");
    let java = project
        .update(cx, |project, cx| project.open_local_buffer(&source, cx))
        .await?;
    let started = Instant::now();
    let report = inspect(project, Input::File(main.clone()), None, cx).await?;
    ensure!(
        report.title == "sample.BytecodeDemo"
            && report.source.as_deref() == Some(&source)
            && report.class_path() == Some(&main),
        "No verified module and source mapping: {:?}",
        report.warnings
    );
    ensure!(
        report.target == Some(17)
            && report.warnings.len() >= 2
            && report
                .sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|row| row.value == "65.0"),
        "JDT compiler target not applied: {:?}",
        report.target
    );
    for category in [
        "Class",
        "Methods",
        "Fields",
        "Signatures",
        "Annotations",
        "Constant pool",
        "Bytecode",
        "JDK API",
        "Compatibility",
    ] {
        ensure!(
            report
                .sections
                .iter()
                .any(|s| s.title == category && !s.rows.is_empty()),
            "Missing section {category}"
        );
    }
    let jump = project
        .update(cx, |project, cx| project.open_jvm_source(&report, 57, cx))
        .await?;
    ensure!(jump.buffer == java, "Wrong source buffer");
    let line = java.read_with(cx, |doc, _| {
        doc.text_for_range(jump.range).collect::<String>()
    });
    ensure!(line.trim() == "items.add(value);", "Wrong source line");
    println!(
        "JDT target 17, compiled Java 21, verified class to source line 57 in {:?}",
        started.elapsed()
    );
    let outer = inspect(
        project,
        Input::Source {
            path: source.clone(),
            position: text::PointUtf16::new(56, 0),
        },
        None,
        cx,
    )
    .await?;
    ensure!(
        outer.class_path() == Some(&main),
        "Wrong JDT enclosing class"
    );
    ensure!(
        inspect(
            project,
            Input::Source {
                path: source.clone(),
                position: text::PointUtf16::new(0, 0),
            },
            None,
            cx
        )
        .await
        .is_err(),
        "A package declaration must not guess the type from the file name"
    );
    println!("Confirmed outer class at line 57 and rejected package-only selection");
    let nested = inspect(
        project,
        Input::Source {
            path: source.clone(),
            position: text::PointUtf16::new(95, 16),
        },
        Some(17),
        cx,
    )
    .await?;
    ensure!(
        nested.title == "sample.BytecodeDemo$Inner" && nested.class_path() == Some(&inner),
        "Nested JDT selection chose {}",
        nested.title
    );
    let code = project
        .update(cx, |project, cx| project.open_jvm_source(&nested, 96, cx))
        .await?;
    assert_eq!(code.buffer, java);
    ensure!(
        project
            .update(cx, |project, cx| project.open_jvm_source(&nested, 1, cx))
            .await
            .is_err(),
        "Unmapped source line accepted"
    );
    println!("JDT inner class selection and reverse source line 96 verified");
    let modern = inspect(
        project,
        Input::File(output.join("ModernApi.class")),
        Some(8),
        cx,
    )
    .await?;
    ensure!(
        modern.sections.iter().any(|s| s.title == "JDK API"
            && s.rows
                .iter()
                .any(|r| r.value.contains("String.isBlank") && r.label.ends_with('✗'))),
        "Missing Java 8 API warning"
    );
    println!("Confirmed exact missing String.isBlank on release 8");
    for (file, major) in [
        ("sample-8.class", "52.0"),
        ("sample-21.class", "65.0"),
        ("sample-25.class", "69.0"),
        ("Preview.class", "69.65535"),
        ("sample-no-debug.class", "69.0"),
    ] {
        let report = inspect(project, Input::File(root.join(file)), None, cx).await?;
        ensure!(
            report
                .sections
                .iter()
                .any(|s| s.title == "Class" && s.rows.iter().any(|r| r.value.starts_with(major))),
            "Wrong class version {major}"
        );
        ensure!(
            report.source.is_none(),
            "Standalone class reused unrelated module source"
        );
        println!("Version {major} without inferred source: {file}");
    }
    for (file, category, metric, value) in [
        ("sample.hprof", "Heap histogram", "Payload", "16384"),
        ("threads.txt", "Thread dump", "Reported deadlocks", "1"),
        ("sample.jfr", "GC and memory", "GC events", "1"),
    ] {
        let report = inspect(project, Input::File(root.join(file)), None, cx).await?;
        ensure!(
            report.sections.iter().any(|s| s.title == category
                && s.rows
                    .iter()
                    .any(|r| r.label.contains(metric) && r.value.starts_with(value))),
            "Missing {metric} in {category}"
        );
        ensure!(
            !format!("{:?}", report.sections).contains("PrivateMarker"),
            "Unfiltered event name"
        );
        println!("Offline {category}: {metric} matched {value}");
    }
    for file in [
        "bad-magic.class",
        "truncated.class",
        "future.class",
        "cut-sample.hprof",
        "cut-threads.txt",
        "cut-sample.jfr",
        "link.hprof",
    ] {
        ensure!(
            inspect(project, Input::File(root.join(file)), None, cx)
                .await
                .is_err(),
            "Invalid input accepted: {file}"
        );
        println!("Rejected {file}");
    }

    for file in ["large.hprof", "sample.jfr"] {
        let cancel = Arc::<AtomicBool>::default();
        let task = project.update(cx, |p, cx| {
            p.inspect_jvm(Input::File(root.join(file)), None, cancel.clone(), cx)
        });
        // The stream and process run on wall time even inside the deterministic dispatcher.
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = task.await;
        timer.join().expect("Cancellation signal");
        ensure!(
            result.is_err() && started.elapsed() < Duration::from_secs(4),
            "Late cancellation"
        );
        println!(
            "Cancelled {file} in {:?} without publishing",
            started.elapsed()
        );
    }
    let mut class = std::fs::read(&main)?;
    let modified = main.metadata()?.modified()?;
    let original = *class.last().context("Empty fixture class")?;
    *class.last_mut().context("Empty fixture class")? = original ^ 1;
    ensure!(main.canonicalize()?.starts_with(root.canonicalize()?));
    // Replace this disposable fixture atomically so the timestamp and length
    // cannot distinguish the new bytes from the inspected output.
    let replacement = output.join("replacement.tmp");
    {
        use std::io::Write as _;
        let mut file = File::create_new(&replacement)?;
        file.write_all(&class)?;
        file.set_modified(modified)?;
    }
    std::fs::rename(replacement, &main)?;
    ensure!(
        project
            .update(cx, |p, cx| p.open_jvm_source(&report, 57, cx))
            .await
            .is_err(),
        "Jump accepted a class replacement of the same size and timestamp"
    );
    println!("Blocked same-size class replacement with original timestamp");
    java.update(cx, |buffer, cx| buffer.set_text("// unsaved fixture", cx));
    ensure!(
        project
            .update(cx, |p, cx| p.open_jvm_source(&nested, 96, cx))
            .await
            .is_err(),
        "Unsaved source accepted"
    );
    ensure!(
        inspect(
            project,
            Input::Source {
                path: source,
                position: text::PointUtf16::new(56, 12),
            },
            None,
            cx
        )
        .await
        .is_err(),
        "Inspected dirty Java"
    );
    println!("Blocked dirty source and stale jump");
    let store = project.read_with(cx, |p, _| p.worktree_store());
    let trust = cx
        .read(TrustedWorktrees::try_get_global)
        .context("Missing trust")?;
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        inspect(project, Input::File(inner), None, cx)
            .await
            .is_err(),
        "Read after revocation"
    );
    println!("Revoked file access");
    Ok(())
}
