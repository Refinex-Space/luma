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
fn partial_composite_reports_cannot_publish_a_standalone_build() -> Result<()> {
    let root = std::env::temp_dir().canonicalize()?;
    let mut data = report(&root);
    data["buildPath"] = json!(":");
    data["includedBuilds"] =
        json!([{"path":":north","alias":"north","directory":root.join("alpha")}]);
    assert!(Report::parse(&serde_json::to_vec(&data)?, &root).is_err());
    data["includedBuilds"] = json!([]);
    data["buildPath"] = json!(":north");
    assert!(Report::parse(&serde_json::to_vec(&data)?, &root).is_err());
    Ok(())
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

#[gpui::test]
async fn sibling_builds_do_not_cancel_each_other(cx: &mut TestAppContext) {
    sibling_builds(cx).await.expect("independent Gradle roots");
}

async fn sibling_builds(cx: &mut TestAppContext) -> Result<()> {
    use crate::worktree_store::WorktreeStoreEvent;
    use util::rel_path::RelPath;
    use worktree::ProjectEntryId;

    let directory = fixture_directory()?;
    let workspace = util::paths::SanitizedPath::new(&directory.path().canonicalize()?)
        .as_path()
        .to_path_buf();
    let left = workspace.join("left");
    let right = workspace.join("right");
    for root in [&left, &right] {
        fs::create_dir_all(root.join("web-ui"))?;
        fs::write(root.join("settings.gradle"), "")?;
        fs::write(root.join("web-ui/build.gradle"), "")?;
    }
    let (project, tree) = local_project(&workspace, json!({}), cx).await;
    let changed = |path: &str, change, cx: &mut TestAppContext| -> Result<()> {
        let entries: UpdatedEntriesSet = Arc::from([(
            RelPath::from_unix_str(path)?.into(),
            ProjectEntryId::from_usize(1),
            change,
        )]);
        project.update(cx, |project, cx| {
            project.on_worktree_store_event(
                project.worktree_store(),
                &WorktreeStoreEvent::WorktreeUpdatedEntries(tree, entries),
                cx,
            );
        });
        Ok(())
    };
    let install = |root: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.set_gradle_project_for_test(
                tree,
                root.to_path_buf(),
                &serde_json::to_vec(&report(root))?,
                cx,
            )
        })
    };
    let first = install(&left, cx)?;
    let second = install(&right, cx)?;
    let (operation, worker) =
        project.update(cx, |project, _| project.gradle.begin(tree, &right))?;
    assert!(
        project
            .update(cx, |project, _| project.gradle.begin(tree, &left))
            .is_err()
    );
    let cancel = |root: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.cancel_gradle(&root.join("web-ui/build.gradle"), cx)
        })
    };
    assert!(!cancel(&left, cx), "wrong root cancelled the active task");
    changed("left/web-ui/build.gradle", PathChange::Updated, cx)?;
    assert!(!operation.cancelled.is_closed());
    project.read_with(cx, |project, cx| {
        assert!(!project.gradle_is_current(&first, cx));
        assert!(project.gradle_is_current(&second, cx));
    });
    let first = install(&left, cx)?;
    let document = project
        .update(cx, |project, cx| {
            project.open_local_buffer(left.join("web-ui/build.gradle"), cx)
        })
        .await?;
    document.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edit\n")], None, cx)
    });
    project.read_with(cx, |project, cx| {
        assert!(!project.gradle_is_current(&first, cx));
        assert!(project.gradle_is_current(&second, cx));
        assert!(Scope::new(project, &left, cx).is_err());
        assert!(Scope::new(project, &right, cx).is_ok());
    });
    assert!(!operation.cancelled.is_closed());
    assert!(cancel(&right, cx));
    assert!(operation.cancelled.is_closed());
    drop(worker);
    for path in [
        "settings.gradle",
        "gradle/shared.gradle.kts",
        "shared/base.gradle",
    ] {
        let first = install(&left, cx)?;
        let second = install(&right, cx)?;
        let (operation, _worker) =
            project.update(cx, |project, _| project.gradle.begin(tree, &left))?;
        changed(path, PathChange::Updated, cx)?;
        assert!(operation.cancelled.is_closed(), "{path}");
        project.read_with(cx, |project, cx| {
            assert!(!project.gradle_is_current(&first, cx), "{path}");
            assert!(!project.gradle_is_current(&second, cx), "{path}");
        });
    }
    let first = install(&left, cx)?;
    let second = install(&right, cx)?;
    let (operation, _worker) =
        project.update(cx, |project, _| project.gradle.begin(tree, &left))?;
    changed("left/settings.gradle", PathChange::Loaded, cx)?;
    changed("left/web-ui/Main.java", PathChange::Removed, cx)?;
    assert!(!operation.cancelled.is_closed());
    changed("left", PathChange::Removed, cx)?;
    assert!(operation.cancelled.is_closed());
    project.read_with(cx, |project, cx| {
        assert!(!project.gradle_is_current(&first, cx));
        assert!(project.gradle_is_current(&second, cx));
    });
    Ok(())
}

#[cfg(unix)]
#[gpui::test]
async fn environment_and_import_share_launcher_resolution(cx: &mut TestAppContext) {
    environment_and_import(cx)
        .await
        .expect("Gradle environment");
}

#[cfg(unix)]
async fn environment_and_import(cx: &mut TestAppContext) -> Result<()> {
    use gpui::BorrowAppContext as _;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let directory = fixture_directory()?;
    let base = directory.path().canonicalize()?;
    let workspace = base.join("workspace");
    let left = workspace.join("left");
    let right = workspace.join("right");
    for root in [&left, &right] {
        fs::create_dir_all(root)?;
        fs::write(root.join("settings.gradle"), "")?;
    }
    let home = base.join("gradle");
    let embedded = workspace.join("gradle");
    let launcher = home.join("bin/gradle");
    for candidate in [&home, &embedded] {
        fs::create_dir_all(candidate.join("bin"))?;
        fs::create_dir(candidate.join("lib"))?;
        fs::write(candidate.join("lib/gradle-core-8.14.3.jar"), "fixture")?;
        let script = candidate.join("bin/gradle");
        fs::write(&script, "#!/bin/sh\ntouch ran\n")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    }
    let roots = std::slice::from_ref(&workspace);
    let path = std::env::join_paths([embedded.join("bin"), home.join("bin")])?;
    assert_eq!(
        environment::installation(None, Some(home.as_os_str()), Some(&path), roots),
        (GradleSource::Environment, Some(launcher.clone()))
    );
    assert_eq!(
        environment::installation(None, None, Some(&path), roots),
        (GradleSource::Path, Some(launcher.clone()))
    );
    assert_eq!(
        environment::installation(None, Some(embedded.as_os_str()), Some(&path), roots),
        (GradleSource::Environment, None)
    );
    assert_eq!(
        environment::installation(None, None, Some(embedded.join("bin").as_os_str()), roots),
        (GradleSource::Missing, None)
    );
    let settings = |chosen: &Path| {
        json!({
            "gradle_installations": {
                (left.to_str().expect("left")):chosen,
                (right.to_str().expect("right")):home
            }
        })
    };
    let (project, tree) = local_project(&workspace, settings(&home), cx).await;
    let inspect = |anchor: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.gradle_environment(anchor.to_owned(), cx)
        })
    };
    let validate = |candidate: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.validate_gradle_home(left.clone(), candidate.to_owned(), cx)
        })
    };
    let prepare = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.prepare_gradle_import(left.clone(), cx)
        })
    };
    let preview = inspect(&left.join("settings.gradle"), cx).await?;
    assert_eq!(preview.tree, tree);
    assert_eq!(preview.root, left);
    assert_eq!(preview.source, GradleSource::Configured);
    assert_eq!(preview.configured.as_ref(), Some(&home));
    assert_eq!(preview.executable.as_ref(), Some(&launcher));
    assert_eq!(preview.launcher_jdk, None);
    let request = prepare(cx).await?;
    assert_eq!(request.executable, launcher);
    let alias = base.join("alias");
    symlink(&home, &alias)?;
    assert_eq!(validate(&alias, cx).await?, home);
    let redirected = base.join("redirected");
    symlink(&embedded, &redirected)?;
    for invalid in [&embedded, &redirected, &launcher, Path::new("relative")] {
        assert!(validate(invalid, cx).await.is_err(), "{invalid:?}");
    }
    let install = |root: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.set_gradle_project_for_test(
                tree,
                root.to_owned(),
                &serde_json::to_vec(&report(root))?,
                cx,
            )
        })
    };
    let first = install(&left, cx)?;
    let second = install(&right, cx)?;
    let apply = |value: Value, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(&value.to_string(), cx)
                    .result()
                    .expect("Gradle settings");
            });
        });
    };
    apply(settings(&embedded), cx);
    project.update(cx, |project, cx| {
        assert!(!project.gradle_is_current(&first, cx));
        assert!(project.gradle_is_current(&second, cx));
        assert!(project.gradle_scope(&request, cx).is_err());
    });
    let invalid = inspect(&left, cx).await?;
    assert_eq!(invalid.source, GradleSource::Configured);
    assert_eq!(invalid.executable, None);
    assert!(prepare(cx).await.is_err());
    assert_eq!(
        inspect(&right, cx).await?.executable.as_ref(),
        Some(&launcher)
    );

    let mut invalid_jdk = settings(&home);
    invalid_jdk["jdk"] = json!({"projects":{(workspace.to_str().expect("workspace")):{"gradle":base.join("missing-jdk")}}});
    apply(invalid_jdk, cx);
    assert!(inspect(&left, cx).await.is_err());
    assert!(prepare(cx).await.is_err());
    apply(settings(&home), cx);
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o600))?;
    assert!(validate(&home, cx).await.is_err());
    assert!(inspect(&left, cx).await?.executable.is_none());
    assert!(prepare(cx).await.is_err());
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    let request = prepare(cx).await?;
    let pending = inspect(&left, cx);
    let store = project.read_with(cx, |project, _| project.worktree_store());
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.restrict(
                    store.downgrade(),
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                );
            })
    });
    assert!(inspect(&left, cx).await.is_err());
    assert!(validate(&home, cx).await.is_err());
    assert!(prepare(cx).await.is_err());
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
    assert!(pending.await.is_err());
    assert!(
        project
            .update(cx, |project, cx| project.gradle_scope(&request, cx))
            .is_err()
    );
    let request = prepare(cx).await?;
    fs::remove_file(home.join("lib/gradle-core-8.14.3.jar"))?;
    assert!(validate(&home, cx).await.is_err());
    assert!(inspect(&left, cx).await?.executable.is_none());
    let scope = project.update(cx, |project, cx| project.gradle_scope(&request, cx))?;
    assert!(request.recheck(&scope).is_err());
    fs::remove_file(&launcher)?;
    assert!(prepare(cx).await.is_err());
    assert!(!left.join("ran").exists() && !right.join("ran").exists());
    Ok(())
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
    let inspect = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.gradle_environment(build.clone(), cx)
        })
    };
    let preview = inspect(cx).await?;
    assert_eq!(preview.source, GradleSource::IncompleteWrapper);
    assert!(preview.executable.is_none());
    assert!(prepare(cx).await.is_err(), "incomplete wrapper");
    fs::write(root.join("gradle/wrapper/gradle-wrapper.jar"), "test")?;
    let properties = root.join("gradle/wrapper/gradle-wrapper.properties");
    symlink(&build, &properties)?;
    assert!(prepare(cx).await.is_err(), "symlinked wrapper input");
    fs::remove_file(&properties)?;
    fs::write(&properties, "test")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o600))?;
    assert!(inspect(cx).await?.executable.is_none());
    assert!(prepare(cx).await.is_err());
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let preview = inspect(cx).await?;
    assert_eq!(preview.source, GradleSource::Wrapper);
    assert_eq!(preview.executable.as_ref(), Some(&executable));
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
    let preview = project
        .update(cx, |project, cx| {
            project.gradle_environment(root.clone(), cx)
        })
        .await
        .expect("inspect local distribution");
    assert_eq!(preview.source, GradleSource::Configured);
    let home = project
        .update(cx, |project, cx| {
            project.validate_gradle_home(root.clone(), installation.into(), cx)
        })
        .await
        .expect("local Gradle home");
    assert_eq!(preview.executable, Some(home.join("bin/gradle")));
    let request = project
        .update(cx, |project, cx| project.prepare_gradle_import(root, cx))
        .await
        .expect("review import");
    assert_eq!(preview.executable.as_ref(), Some(&request.executable));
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
    let preview = project
        .update(cx, |project, cx| {
            project.gradle_environment(source.clone(), cx)
        })
        .await?;
    ensure!(
        preview.source == GradleSource::Wrapper
            && preview.root == root
            && preview.configured.as_ref() == Some(&local)
            && preview.executable.as_ref() == Some(&root.join("gradlew"))
            && preview.launcher_jdk.as_ref() == Some(&launcher.canonicalize()?),
        "Gradle environment did not reflect wrapper and launcher selection"
    );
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

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the isolated Gradle composite with four same-named core modules and local JUnit"]
async fn real_composite_project(cx: &mut TestAppContext) {
    composite_project(cx).await.expect("Gradle composite build");
}

#[cfg(target_os = "macos")]
async fn composite_project(cx: &mut TestAppContext) -> Result<()> {
    use crate::maven::test_run::TestOutcome;
    let base =
        PathBuf::from(std::env::var_os("LUMA_T22_BUILD").context("Missing composite fixture")?);
    ensure!(
        base.parent() == Some(Path::new("/private/tmp"))
            && base
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t22-gradle-"))
            && base.canonicalize()? == base
            && std::env::current_dir()? == base
            && paths::home_dir() == &base.join("home")
            && std::env::var_os("GRADLE_USER_HOME")
                == Some(base.join("gradle-user").into_os_string()),
        "Expected isolated Gradle project"
    );
    let root = base.join("work");
    let installation = std::env::var("LUMA_LOCAL_GRADLE")?;
    let java = std::env::var("JAVA_HOME")?;
    let key = root.to_str().context("Gradle root")?;
    let settings = json!({"maven":{"auto_import":false,"offline":true},"gradle_installations":{(key):installation},
        "jdk":{"projects":{(key):{"gradle":java,"sdk":java}}}});
    let (project, _) = local_project(&root, settings, cx).await;
    ensure!(paths::temp_dir().starts_with(&base));
    cx.update(|cx| cx.set_global(build_snapshot::TestCache(paths::temp_dir().clone())));
    if let Ok(phase) = std::env::var("LUMA_SNAPSHOT_PHASE") {
        let restored = project
            .update(cx, |project, cx| project.gradle_snapshots(root.clone(), cx))
            .await;
        ensure!(
            project.read_with(cx, |p, cx| p.current_gradle_projects(cx).is_empty()
                && p.gradle.running.is_empty())
        );
        match phase.as_str() {
            "reopen" => {
                let [data] = restored.as_slice() else {
                    anyhow::bail!("Missing or ambiguous Gradle snapshot")
                };
                let child = root.join("tools/alpha/settings.gradle");
                let from_child = project
                    .update(cx, |p, cx| p.gradle_snapshots(child, cx))
                    .await;
                ensure!(matches!(from_child.as_slice(), [owner] if owner.build.root == root));
                ensure!(data.build.root == root && data.build.snapshot.modules.len() == 9);
                let engine = data
                    .build
                    .snapshot
                    .modules
                    .iter()
                    .find(|item| item.id == ":north:engine:core")
                    .context("Missing engine")?;
                ensure!(
                    engine.directory == Path::new("tools/alpha/sdk/core")
                        && engine.build == ":north:engine"
                        && engine.sources.iter().any(
                            |source| source.test && source.directory.ends_with("src/test/java")
                        )
                );
                let app = data
                    .build
                    .snapshot
                    .modules
                    .iter()
                    .find(|item| item.id == ":app")
                    .context("Application")?;
                ensure!(app.dependencies.iter().any(|edge| edge.depth.is_none()
                    && edge.selected.as_deref() == Some(":north:engine:core")));
                let file = project
                    .read_with(cx, |p, cx| {
                        p.find_project_path(&root.join("tools/alpha/settings.gradle"), cx)
                    })
                    .context("Settings")?;
                let buffer = project.update(cx, |p, cx| p.open_buffer(file, cx)).await?;
                buffer.update(cx, |buffer, cx| {
                    buffer.edit([(0..0, "// unsaved edit\n")], None, cx)
                });
                ensure!(
                    project
                        .update(cx, |p, cx| p.gradle_snapshots(root.clone(), cx))
                        .await
                        .is_empty()
                );
            }
            "changed" | "added" | "corrupt" => ensure!(restored.is_empty(), "Stale Gradle data"),
            _ => anyhow::bail!("Unexpected phase"),
        }
        println!(
            "Gradle {phase}: no launcher, no live model; build identity and control checks passed"
        );
        return Ok(());
    }
    let request = project
        .update(cx, |project, cx| {
            project.prepare_gradle_import(root.clone(), cx)
        })
        .await?;
    let model = project
        .update(cx, |project, cx| {
            project.import_prepared_gradle(request, cx)
        })
        .await?;
    ensure!(
        model.included_builds.len() == 3 && model.modules.len() == 9,
        "Incomplete build tree"
    );
    let modules = [
        (":core", "core"),
        (":north:core", "tools/alpha/core"),
        (":south:core", "tools/beta/core"),
        (":north:engine:core", "tools/alpha/sdk/core"),
    ];
    for (path, directory) in modules {
        let module = model.module(path).context("Missing core module")?;
        ensure!(
            module.name == "core"
                && module.directory == root.join(directory)
                && model.has_task(&format!("{path}:stamp"))
                && !module.directory.join("stamp.txt").exists()
        );
        ensure!(
            module.source_sets.iter().any(|set| set.name == "test"
                && set.java.contains(&module.directory.join("src/test/java")))
        );
    }
    let app = model.module(":app").context("Application")?;
    for (path, _) in modules {
        ensure!(
            app.dependencies.iter().any(|edge| edge.scope == "compile"
                && edge.source_set == "main"
                && edge.direct == (path != ":north:engine:core")
                && edge.project.as_deref() == Some(path)
                && edge.selected.as_deref() == Some(path)),
            "Wrong project dependency: {path}"
        );
    }
    println!(
        "Four unique :core modules, three direct and one transitive project edges, no user tasks during import"
    );
    let north = root.join("tools/alpha");
    let settings_file = north.join("settings.gradle");
    let opened = project
        .update(cx, |p, cx| {
            p.open_gradle_file(model.clone(), settings_file.clone(), cx)
        })
        .await?;
    ensure!(opened.buffer.read_with(cx, |buffer, cx| {
        buffer
            .file()
            .and_then(|file| file.as_local())
            .is_some_and(|file| file.abs_path(cx) == settings_file)
    }));
    project
        .update(cx, |p, cx| {
            p.run_gradle_task(model.clone(), ":north:engine:core:stamp".into(), cx)
        })
        .await?;
    for (path, directory) in modules {
        let file = root.join(directory).join("stamp.txt");
        if path == ":north:engine:core" {
            ensure!(fs::read_to_string(file)? == "engine");
        } else {
            ensure!(!file.exists(), "Executed a different :core:stamp");
        }
    }
    println!("Opened the north settings file and executed only :north:engine:core:stamp");
    let binding = model
        .test_tasks
        .iter()
        .find(|task| task.task == ":south:core:test" && task.source_set == "test")
        .context("Missing qualified test task")?
        .clone();
    let targets = project
        .update(cx, |p, cx| {
            p.gradle_test_targets(model.clone(), binding, cx)
        })
        .await?;
    let target = targets
        .iter()
        .find(|t| t.selector() == "sample.app.WelcomeTest.usesFallbackRecipient")
        .context("Test method")?;
    let file = root.join("tools/beta/core/src/test/java/sample/app/WelcomeTest.java");
    ensure!(target.path() == file);
    let report = project
        .update(cx, |p, cx| p.run_gradle_test(target.clone(), cx))
        .await?;
    ensure!(
        report.outcome == TestOutcome::Passed && report.cases.len() == 1,
        "Unexpected test outcome: {:?}",
        report.outcome
    );
    let opened = project
        .update(cx, |p, cx| p.open_gradle_test_case(report, 0, cx))
        .await?;
    ensure!(opened.buffer.read_with(cx, |buffer, cx| {
        buffer
            .file()
            .and_then(|file| file.as_local())
            .is_some_and(|source| source.abs_path(cx) == file)
    }));
    ensure!(
        !north.join("core/build/test-results").exists()
            && root
                .join("tools/beta/core/build/test-results/test/TEST-sample.app.WelcomeTest.xml")
                .is_file()
    );
    println!(
        "Only :south:core:test ran usesFallbackRecipient, one result and the matching module source"
    );
    ensure!(settings_file.canonicalize()? == settings_file);
    fs::OpenOptions::new()
        .append(true)
        .open(&settings_file)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(b"\n// updated by isolated test\n")
        })?;
    ensure!(
        project
            .update(cx, |p, cx| p.run_gradle_task(
                model,
                ":south:core:stamp".into(),
                cx
            ))
            .await
            .is_err()
    );
    ensure!(!root.join("tools/beta/core/stamp.txt").exists());
    println!("A changed included settings file invalidated the complete command before launch");
    Ok(())
}

#[test]
fn composite_reports_bind_each_project_and_test_task_to_its_build() -> Result<()> {
    use sha2::{Digest as _, Sha256};
    let temp = fixture_directory()?;
    let directory = temp.path().canonicalize()?;
    let root = directory.join("main");
    let sibling = directory.join("different-name");
    let authorized = BTreeSet::from([sibling.clone()]);
    let key = format!("{:x}", Sha256::digest(b":north"));
    let member_file = directory.join(format!("member-{key}.json"));
    let tasks = directory.join(format!("tests-{key}.json"));
    fs::write(directory.join("test-tasks.json"), "[]")?;
    fs::write(&tasks, "[]")?;
    let mut main = report(&root);
    let link = json!({"path":":north","alias":"north","directory":sibling});
    main["includedBuilds"] = json!([link]);
    let mut part = report(&sibling);
    part["jvmHome"] = main["jvmHome"].clone();
    part["buildPath"] = json!(":north");
    part["modules"][1]["path"] = json!(":north");
    part["modules"][1]["tasks"] = json!([":north:tasks", ":north:lumaGradleModel"]);
    part["modules"][0]["path"] = json!(":north:assets");
    part["modules"][0]["parent"] = json!(":north");
    part["modules"][0]["tasks"] = json!([":north:assets:bundle"]);
    part["modules"][0]["dependencies"] = json!([]);
    main["modules"][0]["dependencies"] = json!([{"sourceSet":"","test":false,"direct":true,"scope":"configuration","configuration":"inputs",
        "from":":assets","requested":"dev.north:assets:1","unresolved":false,"project":":north:assets","selected":":north:assets"}]);
    let load = |data: &Value, allowed: &BTreeSet<PathBuf>| {
        Report::load(
            &root,
            &serde_json::to_vec(data).expect("JSON report"),
            &directory,
            allowed,
        )
    };
    assert!(load(&main, &authorized).is_err());
    fs::write(&member_file, serde_json::to_vec(&part)?)?;
    let model = load(&main, &authorized)?;
    assert!(
        model
            .modules
            .iter()
            .any(|entry| entry.path == ":north:assets"
                && entry.build_path == ":north"
                && entry.tasks == [":north:assets:bundle"])
    );
    assert!(
        model
            .modules
            .iter()
            .any(|entry| entry.path == ":north" && entry.tasks == [":north:tasks"])
    );
    assert!(load(&main, &BTreeSet::new()).is_err());
    let mut duplicate = main.clone();
    duplicate["includedBuilds"] = json!([link, link]);
    assert!(load(&duplicate, &authorized).is_err());
    fs::write(&tasks, r#"[{"task":":assets:bundle","sourceSet":"test"}]"#)?;
    assert!(load(&main, &authorized).is_err());
    fs::write(&tasks, "[]")?;
    for (pointer, value) in [
        ("/buildPath", json!(":other")),
        ("/jvmVersion", json!(17)),
        ("/gradleVersion", json!("9.0")),
        ("/modules/0/directory", json!(root.join("different-name"))),
        ("/modules/0/path", json!(":elsewhere")),
        ("/modules/0/parent", json!(":")),
        ("/modules/1/directory", json!(root)),
        (
            "/includedBuilds",
            json!([{"path":":north:child","alias":"child","directory":sibling}]),
        ),
    ] {
        let mut invalid = part.clone();
        if pointer == "/includedBuilds" {
            invalid["includedBuilds"] = value;
        } else {
            *invalid.pointer_mut(pointer).context("fixture field")? = value;
        }
        fs::write(&member_file, serde_json::to_vec(&invalid)?)?;
        assert!(load(&main, &authorized).is_err(), "{pointer}");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the local Gradle seven-build fixture with shared participants and include cycles"]
async fn real_cyclic_composite_project(cx: &mut TestAppContext) {
    cyclic_composite_project(cx)
        .await
        .expect("Graph-shaped Gradle composite");
}

#[cfg(target_os = "macos")]
async fn cyclic_composite_project(cx: &mut TestAppContext) -> Result<()> {
    let base = PathBuf::from(std::env::var_os("LUMA_T22_CYCLES").context("Isolated Gradle cycle")?);
    ensure!(
        base.parent() == Some(Path::new("/private/tmp"))
            && base
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t22-cycles-"))
            && base.canonicalize()? == base
            && std::env::current_dir()? == base
            && paths::home_dir() == &base.join("home")
            && std::env::var_os("GRADLE_USER_HOME")
                == Some(base.join("gradle-user").into_os_string())
    );
    let root = base.join("work");
    let home = std::env::var("LUMA_LOCAL_GRADLE")?;
    let java = std::env::var("JAVA_HOME")?;
    let key = root.to_str().context("Build root")?;
    let config = json!({"maven":{"auto_import":false,"offline":true},"gradle_installations":{(key):home},"jdk":{"projects":{(key):{"gradle":java}}}});
    let (project, _) = local_project(&root, config, cx).await;
    let request = project
        .update(cx, |p, cx| p.prepare_gradle_import(root.clone(), cx))
        .await?;
    let model = project
        .update(cx, |p, cx| p.import_prepared_gradle(request, cx))
        .await?;
    ensure!(model.modules.len() == 7 && model.included_builds.len() == 6);
    for path in [":", ":A", ":A:AA", ":A:AA:AAA", ":B", ":C", ":D"] {
        ensure!(model.module(path).is_some(), "Missing {path}");
    }
    let shared = model
        .included_builds
        .iter()
        .find(|build| build.path == ":D")
        .context("Missing shared build")?;
    ensure!(shared.directory == root.join("D") && [":B", ":C"].contains(&shared.parent.as_str()));
    ensure!(
        !model.has_task(":B:D:stamp")
            && !model.has_task(":C:D:stamp")
            && model.has_task(":D:stamp")
    );
    ensure!(!shared.directory.join("stamp.txt").exists());
    project
        .update(cx, |p, cx| {
            p.run_gradle_task(model.clone(), ":D:stamp".into(), cx)
        })
        .await?;
    for module in &model.modules {
        ensure!(module.directory.join("stamp.txt").exists() == (module.path == ":D"));
    }
    println!("Seven unique builds, root back-reference and shared child, only :D:stamp ran");
    Ok(())
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the isolated sibling composite and a build file changed during export"]
async fn real_sibling_composite_project(cx: &mut TestAppContext) {
    sibling_composite_project(cx)
        .await
        .expect("Gradle sibling ownership");
}

#[cfg(target_os = "macos")]
async fn sibling_composite_project(cx: &mut TestAppContext) -> Result<()> {
    let base =
        PathBuf::from(std::env::var_os("LUMA_T22_SIBLING").context("Missing Gradle fixture")?);
    ensure!(
        base.parent() == Some(Path::new("/private/tmp"))
            && base
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t22-sibling-"))
            && base.canonicalize()? == base
            && std::env::current_dir()? == base
            && paths::home_dir() == &base.join("home")
            && std::env::var_os("GRADLE_USER_HOME")
                == Some(base.join("gradle-user").into_os_string())
    );
    let root = base.join("work");
    let app = root.join("app");
    let peer = root.join("peer");
    let lib = root.join("lib");
    let file = lib.join("core/build.gradle");
    let home = std::env::var("LUMA_LOCAL_GRADLE")?;
    let java = std::env::var("JAVA_HOME")?;
    let config = json!({
        "maven":{"auto_import":false,"offline":true},
        "gradle_installations":{(root.to_str().context("root")?):home,(app.to_str().context("app")?):home,(peer.to_str().context("peer")?):home},
        "jdk":{"projects":{(root.to_str().context("root")?):{"gradle":java}}}
    });
    let (project, tree) = local_project(&root, config, cx).await;
    ensure!(paths::temp_dir().starts_with(&base));
    cx.update(|cx| cx.set_global(build_snapshot::TestCache(paths::temp_dir().clone())));
    if let Ok(phase) = std::env::var("LUMA_SNAPSHOT_PHASE") {
        let owners = project
            .update(cx, |p, cx| p.gradle_snapshots(file.clone(), cx))
            .await;
        let expected = match phase.as_str() {
            "both" => vec![app.clone(), peer.clone()],
            "single" => vec![peer.clone()],
            "none" => Vec::new(),
            _ => anyhow::bail!("Unexpected phase"),
        };
        ensure!(
            project.read_with(cx, |p, cx| p.current_gradle_projects(cx).is_empty()
                && p.gradle.running.is_empty())
        );
        ensure!(
            owners
                .iter()
                .map(|data| data.build.root.clone())
                .collect::<Vec<_>>()
                == expected,
            "Wrong restored owners: {}",
            owners.len()
        );
        println!(
            "Read-only sibling {phase}: found {} matching composites and no launcher",
            owners.len()
        );
        return Ok(());
    }
    let import = async |directory: &Path, cx: &mut TestAppContext| -> Result<Arc<GradleProject>> {
        let request = project
            .update(cx, |p, cx| {
                p.prepare_gradle_import(directory.to_owned(), cx)
            })
            .await?;
        project
            .update(cx, |p, cx| p.import_prepared_gradle(request, cx))
            .await
    };
    let first = import(&app, cx).await;
    ensure!(
        lib.join("edited").is_file(),
        "Expected an external build change after configuration"
    );
    let stale_rejected =
        first.is_err() && project.read_with(cx, |p, _| p.gradle_project_for_path(&file).is_none());
    println!("Changed sibling rejected before publication: {stale_rejected}");
    let restored = import(&app, cx).await.context("Retry sibling import")?;
    ensure!(restored.has_task(":lib:core:stamp"));
    let script = lib.join("build.gradle");
    let version = runner::InputVersion::read(&script).context("Build version")?;
    let mut notifications = ImportWatch::new(root.clone());
    notifications.record(script.clone(), Some(version));
    ensure!(
        !notifications.conflicts(&restored),
        "Delayed notification rejected the exact version that was imported"
    );
    notifications.record(script.clone(), None);
    notifications.record(script, Some(version));
    ensure!(
        notifications.conflicts(&restored),
        "An editor change cannot be cleared by a disk notification"
    );
    println!("Delayed disk notification matched current inputs, editor change remained invalid");

    let outer = import(&root, cx).await.context("Import outer root")?;
    let correct_owner = project.read_with(cx, |p, _| {
        p.gradle_project_for_path(&file)
            .is_some_and(|owner| Arc::ptr_eq(owner, &restored))
    });
    println!("Specific included root takes precedence over enclosing root: {correct_owner}");
    let second = import(&peer, cx).await.context("Import second owner")?;
    let unambiguous = project.read_with(cx, |p, _| p.gradle_project_for_path(&file).is_none());
    println!("Ambiguous shared child not guessed: {unambiguous}");
    cx.run_until_parked();
    let owners = |cx: &mut TestAppContext| {
        project.update(cx, |p, cx| p.gradle_navigation_roots(file.clone(), cx))
    };
    let active = owners(cx).await;
    ensure!(
        matches!(active.as_slice(), [GradleStructure::Live(a), GradleStructure::Live(b)]
        if Arc::ptr_eq(a, &restored) && Arc::ptr_eq(b, &second))
    );
    project
        .update(cx, |p, _| p.gradle.projects.remove(&peer))
        .context("Second owner")?;
    let mixed = owners(cx).await;
    ensure!(
        matches!(mixed.as_slice(), [GradleStructure::Live(a), GradleStructure::Saved(b)]
        if Arc::ptr_eq(a, &restored) && b.build.root == peer),
        "Shared live and saved owner"
    );
    project
        .update(cx, |p, _| p.gradle.projects.remove(&app))
        .context("First owner")?;
    let saved = owners(cx).await;
    ensure!(
        matches!(saved.as_slice(), [GradleStructure::Saved(a), GradleStructure::Saved(b)]
        if a.build.root == app && b.build.root == peer),
        "An outer build hid a saved owner"
    );
    project.update(cx, |p, _| {
        p.gradle.projects.insert(app.clone(), restored.clone());
        p.gradle.projects.insert(peer.clone(), second.clone());
    });
    println!(
        "Matched both live roots, then a live and saved pair, then two saved owners over a live outer build"
    );
    let (operation, _worker) = project.update(cx, |p, _| p.gradle.begin(tree, &app))?;
    project.update(cx, |p, _| p.gradle.restrict_nested(&lib));
    let revoked = operation.cancelled.is_closed()
        && project.read_with(cx, |p, cx| {
            [&restored, &second, &outer]
                .into_iter()
                .all(|model| !p.gradle_is_current(model, cx))
        });
    println!("Nested restriction cancelled owner and expired all affected models: {revoked}");
    ensure!(
        stale_rejected && correct_owner && unambiguous && revoked,
        "Wrong sibling build lifetime or target"
    );
    Ok(())
}

#[gpui::test]
async fn gradle_nested_alias_during_reimport_uses_the_active_owner(cx: &mut TestAppContext) {
    reimport_owner(cx).await.expect("Nested import ownership");
}

async fn reimport_owner(cx: &mut TestAppContext) -> Result<()> {
    let folder = fixture_directory()?;
    let root = util::paths::SanitizedPath::new(&folder.path().canonicalize()?)
        .as_path()
        .to_path_buf();
    let child = root.join("child");
    let unrelated = root.join("other");
    for directory in [&root, &child, &unrelated] {
        fs::create_dir_all(directory)?;
        fs::write(directory.join("settings.gradle"), "")?;
        fs::write(directory.join("build.gradle"), "")?;
    }
    let resource = unrelated.join("buildSrc/src/main/resources/large.bin");
    fs::create_dir_all(resource.parent().context("resources")?)?;
    fs::File::create_new(&resource)?.set_len(65 * 1024 * 1024)?;
    let parent_input = root.join("buildSrc/src/main/resources/parent.bin");
    let child_input = child.join("buildSrc/src/main/resources/child.bin");
    for (file, mib) in [(&parent_input, 63), (&child_input, 2)] {
        fs::create_dir_all(file.parent().context("buildSrc resources")?)?;
        fs::File::create_new(file)?.set_len(mib * 1024 * 1024)?;
    }
    let (project, tree) = local_project(&root, json!({}), cx).await;
    ensure!(
        cx.update(|cx| composite::prepare_inputs(&project, tree, cx))
            .await?
    );
    let (operation, _worker) = project.update(cx, |project, cx| {
        project.set_gradle_project_for_test(
            tree,
            root.clone(),
            &serde_json::to_vec(&report(&root))?,
            cx,
        )?;
        let scope = Scope::new(project, &child, cx)?;
        let available = composite::participants(&scope, &child)?;
        let mut evidence = runner::observe_inputs(&scope, &child, &BTreeMap::new(), &available);
        ensure!(evidence.get(&resource).is_some_and(Result::is_err));
        ensure!(evidence.get(&parent_input).is_some_and(Result::is_ok));
        ensure!(
            evidence.get(&child_input).is_some_and(Result::is_ok),
            "Parent consumed the sub-build budget"
        );
        ensure!(
            runner::snapshot([&parent_input, &child_input], &scope).is_err(),
            "The aggregate limit must still apply when both builds participate"
        );
        let second = BTreeMap::from([(
            resource.clone(),
            evidence.remove(&resource).context("oversized input")?,
        )]);
        ensure!(
            runner::member_inputs(second, &unrelated, &[]).is_err(),
            "Accepted an oversized build input"
        );
        let active = runner::member_inputs(evidence, &child, &[]);
        ensure!(
            active
                .is_ok_and(|inputs| inputs.contains_key(&child_input)
                    && !inputs.contains_key(&parent_input)),
            "Unrelated oversized input invalidated a sibling"
        );
        project.gradle.begin_import(&scope, &child)
    })?;
    assert!(!project.update(cx, |project, cx| {
        project.cancel_gradle(&root.join("build.gradle"), cx)
    }));
    assert!(!operation.cancelled.is_closed());
    assert!(project.update(cx, |project, cx| {
        project.cancel_gradle(&child.join("build.gradle"), cx)
    }));
    assert!(operation.cancelled.is_closed());
    Ok(())
}
