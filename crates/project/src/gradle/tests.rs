use super::*;

use crate::trusted_worktrees::{self, PathTrust};
use gpui::{Entity, TestAppContext};
use serde_json::{Value, json};
use std::{
    fs,
    time::{Duration, Instant},
};

#[test]
fn task_names_are_scoped_and_cannot_supply_options() {
    assert_eq!(task_owner(":app:test"), Some(":app"));
    assert_eq!(task_owner(":build"), Some(":"));
    for task in [
        "clean",
        ":--offline",
        ":lumaGradleModel",
        ":app:",
        ":app:compile;test",
        ":app:build test",
    ] {
        assert!(task_owner(task).is_none(), "{task}");
    }
}

fn report(root: &Path) -> Value {
    json!({
        "schema":1,"gradleVersion":"8.14.3","jvmVersion":21,"jvmHome":root.join("jdk21"),"incomplete":false,
        "modules":[
            {"path":":assets","name":"assets","parent":":","directory":root.join("web-ui"),
            "sourceSets":[],"catalogs":[],"incomplete":false,"tasks":[":assets:bundle",":other:test",":assets:--scan"],
            "dependencies":[{"sourceSet":"","test":false,"direct":true,"scope":"configuration","configuration":"inputs",
            "from":":assets","requested":"sample:missing:1","unresolved":true}]},
            {"path":":","name":"sample","directory":root,"incomplete":false,"sourceSets":[],"dependencies":[],
            "catalogs":[],"tasks":[":tasks",":tasks",":lumaGradleModel"]}
        ]
    })
}

#[test]
fn physical_directory_and_logical_path_are_independent() -> Result<()> {
    let root = std::env::temp_dir().canonicalize()?;
    let model = runner::sample(
        WorktreeId::from_usize(1),
        root.clone(),
        Selection::default(),
        &serde_json::to_vec(&report(&root))?,
    )?;
    assert!(model.incomplete);
    let assets = model
        .module_for_directory(&root.join("web-ui"))
        .context("custom directory")?;
    assert_eq!(assets.path, ":assets");
    assert!(assets.source_sets.is_empty() && assets.incomplete);
    assert!(model.has_task(":assets:bundle") && model.has_task(":tasks"));
    for task in [
        ":other:test",
        ":assets:--scan",
        ":lumaGradleModel",
        ":assets:bund",
        "tasks",
    ] {
        assert!(!model.has_task(task));
    }
    Ok(())
}

#[test]
fn filtered_test_tasks_reject_unbound_or_ambiguous_source_sets() -> Result<()> {
    let root = std::env::temp_dir().canonicalize()?;
    let mut data = report(&root);
    let binding = json!({"task":":assets:bundle","sourceSet":"test"});
    let parse = |data: &Value| {
        runner::sample(
            WorktreeId::from_usize(1),
            root.clone(),
            Selection::default(),
            &serde_json::to_vec(data)?,
        )
    };
    data["testTasks"] = json!([binding]);
    assert!(parse(&data).is_err(), "the task has no source set");
    let source = json!({"name":"test","test":true,"java":[root.join("web-ui/spec")],"resources":[],"classes":[root.join("web-ui/build/test")]});
    data["modules"][0]["sourceSets"] = json!([source]);
    parse(&data)?;
    for invalid in [
        json!([binding, binding]),
        json!([{"task":":assets:bund","sourceSet":"test"}]),
        json!([{"task":":assets:bundle","sourceSet":"missing"}]),
        json!([{"task":":tasks","sourceSet":"test"}]),
        json!([{"task":":assets:bundle --scan","sourceSet":"test"}]),
    ] {
        data["testTasks"] = invalid;
        assert!(parse(&data).is_err());
    }
    Ok(())
}

#[test]
fn unsupported_reports_and_outside_paths_are_rejected() -> Result<()> {
    let root = std::env::temp_dir().canonicalize()?.join("build");
    let parse = |data: Value| Report::parse(&serde_json::to_vec(&data).expect("serialize"), &root);
    for (pointer, invalid) in [
        ("/schema", json!(9)),
        ("/modules/0/directory", json!(root.join("../sibling"))),
        ("/modules/0/directory", json!(root.parent())),
        ("/modules/0/parent", json!(":other")),
        ("/modules/0/path", json!(":")),
        ("/modules/0/dependencies/0/scope", json!("compile")),
        ("/modules/0/dependencies/0/from", json!(":unknown")),
        ("/modules/0/dependencies/0/unresolved", json!("false")),
    ] {
        let mut value = report(&root);
        *value.pointer_mut(pointer).context("fixture field")? = invalid;
        assert!(parse(value).is_err(), "{pointer}");
    }
    let mut external = report(&root);
    external["modules"][0]["buildFile"] = json!(root.join("other/build.gradle"));
    assert!(parse(external).is_err());
    assert!(Report::parse(&vec![b' '; runner::REPORT_LIMIT + 1], &root).is_err());
    Ok(())
}

#[test]
fn editing_a_source_file_does_not_invalidate_the_build_model() {
    assert!(!is_control(Path::new(".gradle")));
    for path in [
        "settings.gradle",
        "a/build.gradle.kts",
        "gradle/libs.versions.toml",
        "gradle/custom.toml",
        "gradle/wrapper/gradle-wrapper.jar",
        "buildSrc/src/main/java/Plugin.java",
        "gradle.lockfile",
    ] {
        assert!(is_control(Path::new(path)), "{path}");
    }
    for path in [
        "src/Main.java",
        "pom.xml",
        ".gradle",
        ".gradle/8.14/config.bin",
        "example/.gradle/work/temporary.gradle",
        "build/classes/Main.class",
        "Cargo.toml",
    ] {
        assert!(!is_control(Path::new(path)), "{path}");
    }
}

#[test]
fn cancellation_rejects_a_second_operation_until_cleanup() -> Result<()> {
    let mut state = State::default();
    let id = WorktreeId::from_usize(5);
    let (operation, worker) = state.begin(id, Path::new("/sample"))?;
    assert!(state.begin(id, Path::new("/sample")).is_err());
    let signal = operation.cancelled.clone();
    drop(operation);
    assert!(signal.is_closed() && state.begin(id, Path::new("/sample")).is_err());
    drop(worker);
    let (operation, _worker) = state.begin(id, Path::new("/sample"))?;
    assert!(state.cancel(id));
    assert!(operation.cancelled.is_closed() && !state.cancel(id));
    Ok(())
}

async fn local_project(
    root: &Path,
    settings: Value,
    cx: &mut TestAppContext,
) -> (Entity<Project>, WorktreeId) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let mut store = SettingsStore::test(cx);
        store
            .set_user_settings(&settings.to_string(), cx)
            .result()
            .expect("Gradle settings");
        cx.set_global(store);
        trusted_worktrees::init(Default::default(), cx);
    });
    let project =
        Project::test_with_worktree_trust(::fs::RealFs::new(None, cx.executor()), [root], cx).await;
    let (tree, store) = project.read_with(cx, |project, cx| {
        (
            project
                .find_project_path(root, cx)
                .expect("test worktree")
                .worktree_id,
            project.worktree_store(),
        )
    });
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.trust(
                    &store,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                );
            })
    });
    (project, tree)
}

#[cfg(unix)]
#[gpui::test]
async fn confirmation_cannot_be_reused_for_changed_files(cx: &mut TestAppContext) {
    confirmation(cx)
        .await
        .expect("confirmation must bind to the same root and inputs");
}

#[cfg(unix)]
async fn confirmation(cx: &mut TestAppContext) -> Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let directory = fixture_directory()?;
    let root = directory.path().canonicalize()?;
    assert_eq!(fs::metadata(&root)?.permissions().mode() & 0o077, 0);
    fs::create_dir_all(root.join("gradle/wrapper"))?;
    fs::create_dir(root.join("app"))?;
    let build = root.join("app/build.gradle");
    fs::write(&build, "")?;
    fs::write(root.join("settings.gradle"), "include ':app'")?;
    let executable = root.join("gradlew");
    fs::write(&executable, "#!/bin/sh\ntouch ran\n")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let (project, _) = local_project(&root, json!({}), cx).await;
    let prepare = |cx: &mut TestAppContext| {
        project.update(cx, |p, cx| p.prepare_gradle_import(build.clone(), cx))
    };
    assert!(prepare(cx).await.is_err(), "incomplete wrapper");
    fs::write(root.join("gradle/wrapper/gradle-wrapper.jar"), "test")?;
    let properties = root.join("gradle/wrapper/gradle-wrapper.properties");
    symlink(&build, &properties)?;
    assert!(prepare(cx).await.is_err(), "symlinked wrapper input");
    fs::remove_file(&properties)?;
    fs::write(&properties, "test")?;
    let request = prepare(cx).await?;
    assert!(request.wrapper && request.root == root && request.executable == executable);
    fs::write(&properties, "edit")?;
    let failed = project
        .update(cx, |p, cx| p.import_prepared_gradle(request, cx))
        .await;
    assert!(failed.is_err() && !root.join("ran").exists());
    let request = prepare(cx).await?;
    fs::write(root.join("app/settings.gradle"), "")?;
    assert!(
        project
            .update(cx, |p, cx| p.import_prepared_gradle(request, cx))
            .await
            .is_err()
    );
    assert!(!root.join("ran").exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "requires the isolated offline Gradle method selection workspace"]
async fn real_filtered_gradle_tests(cx: &mut TestAppContext) {
    use crate::maven::test_run::{TestOutcome, TestStatus};
    let home =
        PathBuf::from(std::env::var_os("LUMA_GRADLE_METHOD_HOST").expect("isolated workspace"));
    assert_eq!(home.parent(), Some(Path::new("/private/tmp")));
    assert!(
        home.file_name()
            .is_some_and(|value| value.to_string_lossy().starts_with("luma-gradle-method-"))
    );
    assert_eq!(home.canonicalize().expect("sandbox"), home);
    assert_eq!(paths::home_dir(), &home.join("home"));
    assert_eq!(
        std::env::var_os("GRADLE_USER_HOME"),
        Some(home.join("cache").into_os_string())
    );
    let root = home.join("orders");
    assert!(!root.join("gradlew").exists());
    let installation = std::env::var("LUMA_LOCAL_GRADLE").expect("offline distribution");
    let settings = json!({"maven":{"auto_import":false},"gradle_installations":{(root.to_str().expect("root")):installation}});
    let (project, _) = local_project(&root, settings, cx).await;
    let request = project
        .update(cx, |project, cx| project.prepare_gradle_import(root, cx))
        .await
        .expect("review import");
    let model = project
        .update(cx, |project, cx| {
            project.import_prepared_gradle(request, cx)
        })
        .await
        .expect("import");
    let discover = async |task: &str, cx: &mut TestAppContext| {
        let task = model
            .test_tasks
            .iter()
            .find(|binding| binding.task == task)
            .expect("imported test task")
            .clone();
        project
            .update(cx, |project, cx| {
                project.gradle_test_targets(model.clone(), task, cx)
            })
            .await
            .expect("targets")
    };
    let targets = discover(":shop:test", cx).await;
    let run = async |target: GradleTestTarget, cx: &mut TestAppContext| {
        project
            .update(cx, |project, cx| project.run_gradle_test(target, cx))
            .await
            .expect("run")
    };
    let class = targets
        .iter()
        .find(|t| t.selector() == "shop.OrderServiceTest")
        .expect("class");
    let report = run(class.clone(), cx).await;
    assert_eq!(report.outcome, TestOutcome::Failed);
    assert_eq!(report.cases.len(), 2);
    let index = report
        .cases
        .iter()
        .position(|case| case.name == "emptyOrder" && case.status == TestStatus::Failed)
        .expect("failed test");
    assert_eq!(report.cases.get(index).and_then(|case| case.line), Some(24));
    let location = project
        .update(cx, |project, cx| {
            project.open_gradle_test_case(report.clone(), index, cx)
        })
        .await
        .expect("source");
    assert!(location.buffer.read_with(cx, |buffer, cx| {
        buffer
            .file()
            .and_then(|file| file.as_local())
            .is_some_and(|file| file.abs_path(cx) == class.path())
    }));
    let retry = report.retry(index).expect("method retry");
    assert_eq!(retry.selector(), "shop.OrderServiceTest.emptyOrder");
    let retry = run(retry, cx).await;
    assert_eq!(retry.outcome, TestOutcome::Failed);
    assert_eq!(retry.cases.len(), 1);
    let other = discover(":shop:shopChecks", cx)
        .await
        .into_iter()
        .find(|t| t.method() == Some("regularOrder"))
        .expect("custom task");
    let passed = run(other, cx).await;
    assert_eq!(passed.outcome, TestOutcome::Passed);
    assert_eq!(passed.cases.len(), 1);
    assert!(passed.retry(0).is_none());
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "requires the isolated Gradle distributions, JDKs and offline fixture from T17/host.mjs"]
async fn real_project(cx: &mut TestAppContext) {
    exercise(cx).await.expect("isolated Gradle workflow");
}

#[cfg(target_os = "macos")]
async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    let input = |key: &str| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .context("missing isolated Gradle fixture")
    };
    let folder = input("LUMA_T17_HOST")?;
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("luma-t17-"))
            && folder.canonicalize()? == folder
            && paths::home_dir() == &folder.join("home"),
        "unexpected home"
    );
    let root = folder.join("multiproject");
    let launcher = input("LUMA_GRADLE_JVM")?;
    let project_sdk = input("LUMA_PROJECT_SDK")?;
    let local = input("LUMA_LOCAL_GRADLE")?;
    let key = root.to_str().context("root")?;
    let settings = json!({
        "gradle_installations":{(key):local},
        "jdk":{"projects":{(key):{"gradle":launcher,"sdk":project_sdk}}},
        "maven":{"auto_import":false,"offline":true}
    });
    let (project, tree) = local_project(&root, settings, cx).await;
    let source = root.join("app/src/main/java/sample/app/Welcome.java");
    let prepare = |cx: &mut TestAppContext| {
        project.update(cx, |p, cx| p.prepare_gradle_import(source.clone(), cx))
    };
    let first = prepare(cx).await?;
    ensure!(
        first.wrapper && first.root == root && first.executable == root.join("gradlew"),
        "wrapper not selected"
    );
    ensure!(
        !root.join("app/build").exists(),
        "preflight executed a build"
    );
    let imported = Instant::now();
    let model = project
        .update(cx, |p, cx| p.import_prepared_gradle(first, cx))
        .await?;
    ensure!(
        model.wrapper
            && model.gradle_version == "8.14.3"
            && model.tree == tree
            && !model.incomplete
            && model.modules.len() == 4
            && model.jvm_version == 21
            && model.jvm_home.canonicalize()? == launcher.canonicalize()?
            && model.project_sdk.as_ref() == Some(&project_sdk),
        "wrong build inputs: wrapper={}, gradle={}, same_tree={}, incomplete={:?}, jvm={}, same JVM path={}, chosen={}, sdk={}, installation={}",
        model.wrapper,
        model.gradle_version,
        model.tree == tree,
        model
            .modules
            .iter()
            .filter(|m| m.incomplete)
            .map(|m| m.path.clone())
            .collect::<Vec<_>>(),
        model.jvm_version,
        model.jvm_home.canonicalize()? == launcher.canonicalize()?,
        model.launcher_jdk.as_ref() == Some(&launcher),
        model.project_sdk.as_ref() == Some(&project_sdk),
        model.origin.selection.installation.as_ref() == Some(&local)
    );
    let app = model.module(":app").context("app")?;
    let assets = model.module(":assets").context("asset configuration")?;
    let compile = app
        .source_sets
        .iter()
        .find(|set| set.name == "main")
        .context("Java source set")?;
    ensure!(
        compile.compiler_version == Some(17)
            && compile.java.iter().any(|path| source.starts_with(path))
            && app
                .source_sets
                .iter()
                .any(|set| set.name == "test" && set.test),
        "toolchain or test roots"
    );
    ensure!(
        assets.source_sets.is_empty()
            && assets
                .dependencies
                .iter()
                .any(|edge| edge.configuration == "assetDependencies"
                    && edge.scope == "configuration"
                    && edge.direct),
        "assets"
    );
    ensure!(
        app.dependencies
            .iter()
            .any(|edge| edge.direct && edge.project.as_deref() == Some(":core") && !edge.test)
            && app
                .dependencies
                .iter()
                .any(|edge| edge.from.as_deref() == Some(":core")
                    && !edge.direct
                    && edge.requested == "org.apache.commons:commons-lang3:3.18.0"
                    && edge.selected.as_deref() == Some("org.apache.commons:commons-lang3:3.19.0")
                    && edge.reason.as_deref() == Some("CONFLICT_RESOLUTION"))
            && app
                .catalogs
                .iter()
                .any(|entry| entry.alias == "commons.app"
                    && entry.version.as_deref() == Some("3.19.0")),
        "catalog or dependency arbitration"
    );
    println!(
        "PASS wrapper 8.14.3, 4 projects, Gradle JVM 21, project SDK 25, compiler 17, {} edges, version catalog, conflict and non-JVM configuration in {:?}",
        model
            .modules
            .iter()
            .map(|m| m.dependencies.len())
            .sum::<usize>(),
        imported.elapsed()
    );
    let catalog = model.catalog_files.first().context("catalog file")?.clone();
    let location = project
        .update(cx, |p, cx| {
            p.open_gradle_file(model.clone(), catalog.clone(), cx)
        })
        .await?;
    ensure!(
        location.buffer.read_with(cx, |buffer, cx| buffer
            .file()
            .and_then(|file| file.as_local())
            .is_some_and(|file| file.abs_path(cx) == catalog)),
        "wrong catalog"
    );
    ensure!(
        project
            .update(cx, |p, cx| p.open_gradle_file(
                model.clone(),
                source.clone(),
                cx
            ))
            .await
            .is_err(),
        "unlisted file"
    );
    let run = |task: &str, cx: &mut TestAppContext| {
        project.update(cx, |p, cx| {
            p.run_gradle_task(model.clone(), task.into(), cx)
        })
    };
    ensure!(
        run(":app:te", cx).await.is_err(),
        "abbreviated task accepted"
    );
    let failure = run(":sampleFailure", cx)
        .await
        .expect_err("intentional Gradle failure")
        .to_string();
    ensure!(
        failure.contains("exit") && !failure.contains("sample-private-detail"),
        "unexpected task failure {failure}"
    );
    println!(
        "PASS catalog navigation, rejection of unlisted file and abbreviated task, private failure details withheld"
    );
    for revoked in [false, true] {
        let marker = root.join("hold.pid");
        let task = run(":holdBuild", cx);
        let deadline = Instant::now() + Duration::from_secs(70);
        loop {
            if marker.is_file() && !fs::read_to_string(&marker)?.is_empty() {
                break;
            }
            if Instant::now() > deadline {
                drop(task);
                anyhow::bail!("Gradle hold task did not start");
            }
            cx.executor().timer(Duration::from_millis(100)).await;
        }
        let worker = fs::read_to_string(&marker)?.trim().parse::<i32>()?;
        let worker = rustix::process::Pid::from_raw(worker).context("Gradle process")?;
        ensure!(run(":tasks", cx).await.is_err(), "parallel work");
        if revoked {
            let trees = project.read_with(cx, |project, _| project.worktree_store());
            cx.update(|cx| {
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust")
                    .update(cx, |trusted, cx| {
                        trusted.restrict(
                            trees.downgrade(),
                            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                            cx,
                        );
                    })
            });
        } else {
            ensure!(
                project.update(cx, |p, cx| p.cancel_gradle(&source, cx)),
                "cancel"
            );
        }
        let stopped = task.await.expect_err("stopped").to_string();
        ensure!(
            rustix::process::test_kill_process(worker) == Err(rustix::io::Errno::SRCH)
                && !root.join("hold.done").exists(),
            "Gradle daemon still alive: {stopped}"
        );
        fs::remove_file(marker)?;
        if revoked {
            ensure!(
                !project.read_with(cx, |p, cx| p.gradle_is_current(&model, cx))
                    && run(":build", cx).await.is_err(),
                "revoked build"
            );
            println!("PASS trust revoked, daemon exited and previous report expired");
        } else {
            println!("PASS running Wrapper task cancelled, rejected parallel task, daemon exited");
            run(":build", cx).await?;
            ensure!(
                root.join("app/build/test-results/test/TEST-sample.app.WelcomeTest.xml")
                    .is_file()
                    && root.join("assets/build/distributions/assets.zip").is_file(),
                "task outputs"
            );
            println!("PASS recovery, :build produced Java test results and asset bundle");
        }
    }
    Ok(())
}
