use super::*;

#[test]
fn maven_project_options_cannot_change_execution_authority() {
    let mut config = MavenSettingsContent::default();
    let local = MavenSettingsContent {
        auto_import: Some(true),
        offline: Some(false),
        home: Some("untrusted".into()),
        settings: Some("untrusted".into()),
        runner_java_home: Some("untrusted".into()),
        use_wrapper: Some(true),
        download_sources: Some(true),
        skip_tests: Some(true),
        threads: Some("2C".into()),
        ..Default::default()
    };
    apply_build_options(&mut config, &local);
    assert_eq!(
        config,
        MavenSettingsContent {
            skip_tests: Some(true),
            threads: Some("2C".into()),
            ..Default::default()
        }
    );
}

#[test]
fn maven_dependency_download_limits_filters_to_one_coordinate() -> anyhow::Result<()> {
    let download = |dependency| {
        MavenAction::Download {
            sources: true,
            documentation: true,
            dependency: Some(dependency),
        }
        .goals()
    };
    assert_eq!(
        download("org.example:inventory:jar:1")?,
        [
            "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:sources",
            "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:resolve",
            "-Dclassifier=javadoc",
            "-DincludeGroupIds=org.example",
            "-DincludeArtifactIds=inventory",
        ]
    );
    for invalid in ["org.example:a,b:1", "org.example:-Dexec:1", "a", "*:b:1"] {
        assert!(download(invalid).is_err());
    }
    Ok(())
}

#[test]
fn maven_goals_never_become_cli_options() {
    assert!(
        runner::goals(
            "clean test org.apache.maven.plugins:maven-help-plugin:3.5.1:active-profiles"
        )
        .is_ok()
    );
    for value in [
        "",
        "-v",
        "test -DskipTests",
        "-f sub/pom.xml",
        "test;exit",
        "compile && echo",
        "verify\ninstall",
        "-Pprofile",
        "../../mvn",
        "g:a::goal",
    ] {
        assert!(runner::goals(value).is_err(), "{value}");
    }
}

use crate::trusted_worktrees;
use futures::StreamExt as _;
use gpui::{BorrowAppContext as _, TestAppContext};
use serde_json::json;
use settings::SettingsStore;

#[test]
fn test_run_outcome_is_independent_of_the_imported_maven_model() {
    let mut root = MavenProject::new(
        PathBuf::from("orders"),
        WorktreeId::from_usize(1),
        &Default::default(),
    );
    let model = Arc::new(MavenModel {
        modules: Vec::new(),
        profiles: Vec::new(),
        graph: None,
    });
    root.model = Some(model.clone());
    for outcome in [
        test_run::TestOutcome::Failed,
        test_run::TestOutcome::AllSkipped,
        test_run::TestOutcome::Passed,
    ] {
        root.status = MavenStatus::Tested(outcome);
        assert!(
            root.current_model()
                .is_some_and(|current| Arc::ptr_eq(current, &model))
        );
        root.stale = true;
        assert!(root.current_model().is_none());
        root.stale = false;
    }
    for status in [
        MavenStatus::Failed("bad POM".to_owned()),
        MavenStatus::Syncing,
        MavenStatus::Cancelled,
        MavenStatus::Restricted,
    ] {
        root.status = status;
        assert!(root.current_model().is_none());
    }
}

#[test]
fn test_run_status_cannot_invalidate_its_own_generated_sources() {
    let mut root = MavenProject::new(
        PathBuf::from("orders"),
        WorktreeId::from_usize(1),
        &Default::default(),
    );
    root.status = MavenStatus::Ready;
    let ready = root.processing_inputs();
    root.status = MavenStatus::Running("surefire:test".into());
    assert_eq!(root.processing_inputs(), ready);
    root.status = MavenStatus::Succeeded;
    assert_eq!(root.processing_inputs(), ready);
    root.stale = true;
    assert_ne!(root.processing_inputs(), ready);
    root.stale = false;
    root.revision += 1;
    assert_ne!(root.processing_inputs(), ready);
    let current = root.processing_inputs();
    root.status = MavenStatus::Restricted;
    assert_ne!(root.processing_inputs(), current);
}

async fn workspace(
    root: &Path,
    config: serde_json::Value,
    cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<MavenStore>, Arc<fs::FakeFs>) {
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings
            .set_user_settings(&json!({"maven":config}).to_string(), cx)
            .result()
            .expect("user settings");
        cx.set_global(settings);
        trusted_worktrees::init(Default::default(), cx);
    });
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(root,json!({"pom.xml":"", "library":{"pom.xml":""},"application":{"pom.xml":""},"target":{"pom.xml":""},"Main.java":""})).await;
    let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
    let store = project.update(cx, |project, cx| project.maven(cx));
    advance(cx);
    (project, store, fs)
}

fn advance(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
}

fn trust(project: &Entity<Project>, cx: &mut TestAppContext) {
    let (trust, tree, store) = project.read_with(cx, |project, cx| {
        (
            TrustedWorktrees::try_get_global(cx).expect("trust"),
            project.worktrees(cx).next().expect("tree").read(cx).id(),
            project.worktree_store(),
        )
    });
    trust.update(cx, |trusted, cx| {
        trusted.trust(
            &store,
            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
            cx,
        )
    });
    advance(cx);
}

async fn cold_maven_project(cx: &mut TestAppContext) -> (Entity<Project>, WorktreeId, PathBuf) {
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings.set_user_settings(
            r#"{"maven":{"auto_import":true,"offline":true,"require_wrapper":true,"use_maven_config":false}}"#, cx,
        ).result().expect("offline Maven settings");
        cx.set_global(settings);
        trusted_worktrees::init(Default::default(), cx);
    });
    // Only the worktree index has these paths. Launcher validation must fail
    // before starting a real process, regardless of the machine's Maven setup.
    let root = Path::new(util::path!("/luma-maven-reload-fixture"));
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        json!({"another":{"pom.xml":""},"selected":{"pom.xml":""}}),
    )
    .await;
    let project = Project::test_with_worktree_trust(fs, [root], cx).await;
    trust(&project, cx);
    let tree = project.read_with(cx, |project, cx| {
        assert!(project.maven_store().is_none());
        project
            .find_project_path(root, cx)
            .expect("root")
            .worktree_id
    });
    (project, tree, root.join("selected"))
}

fn reload_selected_reactor(
    project: &mut Project,
    tree: WorktreeId,
    directory: &Path,
    cx: &mut Context<Project>,
) -> Task<anyhow::Result<()>> {
    match project.prepare_maven_reload(tree, directory, cx) {
        Ok(request) => project.reload_maven_root(request, cx),
        Err(error) => Task::ready(Err(error)),
    }
}

#[gpui::test]
async fn maven_root_confirmation_cannot_follow_an_edited_descriptor_or_changed_runtime(
    cx: &mut TestAppContext,
) {
    let (project, tree, directory) = cold_maven_project(cx).await;
    let prepare = |cx: &TestAppContext| {
        project.read_with(cx, |project, cx| {
            assert!(project.maven_store().is_none());
            project
                .prepare_maven_reload(tree, &directory, cx)
                .expect("first approval")
        })
    };
    let request = prepare(cx);
    let files = project.read_with(cx, |project, _| project.fs().clone());
    files
        .as_fake()
        .insert_file(directory.join("pom.xml"), b"<project/>".to_vec())
        .await;
    advance(cx);
    assert!(
        project
            .update(cx, |project, cx| project.reload_maven_root(request, cx))
            .await
            .is_err()
    );
    let request = prepare(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings
                    .project
                    .maven
                    .get_or_insert_default()
                    .importer_java_home = Some(util::path!("/other-jdk").into());
            });
        });
    });
    assert!(
        project
            .update(cx, |project, cx| project.reload_maven_root(request, cx))
            .await
            .is_err()
    );
    assert!(project.read_with(cx, |project, _| project.maven_store().is_none()));
}

#[gpui::test]
async fn maven_root_first_reload_waits_for_discovery_and_skips_siblings(cx: &mut TestAppContext) {
    let (project, tree, selected) = cold_maven_project(cx).await;
    let reload = project.update(cx, |project, cx| {
        reload_selected_reactor(project, tree, &selected, cx)
    });
    cx.run_until_parked();
    assert!(!reload.is_ready(), "discovery has not completed");
    let busy = project.update(cx, |project, cx| {
        reload_selected_reactor(project, tree, &selected, cx)
    });
    assert_eq!(
        busy.await.expect_err("duplicate reload").to_string(),
        i18n::t("Maven is already running")
    );
    advance(cx);
    assert_eq!(
        reload.await.expect_err("fake launcher").to_string(),
        i18n::t("Maven import failed. Check the Maven settings and try again.")
    );
    project.read_with(cx, |project, cx| {
        let store = project.maven_store().expect("Maven store").read(cx);
        assert!(store.running().is_none() && store.queue.is_empty());
        assert_eq!(store.roots().count(), 2);
        assert_eq!(store.generation, 1);
        for reactor in store.roots() {
            assert_eq!(reactor.build.is_some(), reactor.directory == selected);
            if reactor.directory != selected {
                assert_eq!(reactor.status, MavenStatus::Discovered);
            }
        }
    });
}

#[gpui::test]
async fn maven_root_cancel_and_revocation_invalidate_pending_discovery(cx: &mut TestAppContext) {
    let (project, tree, selected) = cold_maven_project(cx).await;
    let start = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            reload_selected_reactor(project, tree, &selected, cx)
        })
    };
    let cancelled = start(cx);
    let store = project.read_with(cx, |project, _| {
        project.maven_store().expect("store").clone()
    });
    store.update(cx, |store, cx| store.cancel(cx));
    assert_eq!(
        cancelled.await.expect_err("cancelled").to_string(),
        i18n::t("Maven import cancelled")
    );
    let pending = start(cx);
    let worktrees = project.read_with(cx, |project, _| project.worktree_store());
    let trust = cx.read(|cx| TrustedWorktrees::try_get_global(cx).expect("trust"));
    trust.update(cx, |trusted, cx| {
        let paths = collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
        trusted.restrict(worktrees.downgrade(), paths.clone(), cx);
        trusted.trust(&worktrees, paths, cx);
    });
    advance(cx);
    assert!(pending.await.is_err());
    store.read_with(cx, |store, _| {
        assert_eq!(store.generation, 0);
        assert!(store.roots().all(|root| root.build.is_none()));
    });
}

#[gpui::test]
async fn maven_root_rejects_missing_targets_members_and_busy_jobs(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({}), cx).await;
    let tree = store.read_with(cx, |store, _| store.get(root).expect("root").worktree);
    let start = |directory: PathBuf, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            reload_selected_reactor(project, tree, &directory, cx)
        })
    };
    assert!(start(root.to_owned(), cx).await.is_err());
    trust(&project, cx);
    assert!(start(root.join("missing"), cx).await.is_err());
    store.update(cx, |store, _| {
        store.members.insert(root.join("library"));
    });
    assert!(start(root.join("library"), cx).await.is_err());
    store.update(cx, |store, _| {
        assert_eq!(store.generation, 0);
        store.job = Some(test_job(tree, root));
        store
            .queue
            .insert(root.join("application"), ImportReason::Requested(tree));
    });
    assert_eq!(
        start(root.join("application"), cx)
            .await
            .expect_err("busy")
            .to_string(),
        i18n::t("Maven is already running")
    );
    store.read_with(cx, |store, _| {
        assert_eq!(store.running(), Some(root));
        assert!(!store.job.as_ref().expect("existing job").cancel_requested);
        assert_eq!(store.queue.len(), 1);
    });
}

#[gpui::test]
async fn maven_root_test_jdk_changes_are_scoped_to_the_running_module(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let other = Path::new(util::path!("/other"));
    let (project, store, _) = workspace(root, json!({}), cx).await;
    trust(&project, cx);
    let change = |jdk: serde_json::Value, cx: &mut TestAppContext| {
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_user_settings(&json!({"jdk":jdk}).to_string(), cx)
                .result()
                .expect("JDK settings");
        });
        cx.run_until_parked();
    };
    let home = util::path!("/jdks/17");
    let root_key = root.to_str().expect("root key");
    let other_key = other.to_str().expect("other key");
    for binding in [
        json!({"default": home}),
        json!({"projects":{(root_key):{"sdk":home}}}),
        json!({"projects":{(root_key):{"compiler":home}}}),
        json!({"projects":{(root_key):{"maven_runner":home}}}),
        json!({"projects":{(root_key):{"maven_toolchain":home}}}),
        json!({"projects":{(root_key):{"runs":{"test":home}}}}),
        json!({"projects":{(root_key):{"modules":{"library":{"sdk":home}}}}}),
    ] {
        change(json!({}), cx);
        store.update(cx, |store, _| {
            let tree = store.get(root).expect("root").worktree;
            let mut job = test_job(tree, root);
            job.import = false;
            job.test_module = Some(root.join("library"));
            store.job = Some(job);
        });
        change(
            json!({"projects":{(other_key):{"maven_runner":home}, (root_key):{"modules":{"application":{"sdk":home}}}}}),
            cx,
        );
        assert!(store.read_with(cx, |store, _| {
            !store.job.as_ref().expect("running test").cancel_requested
        }));
        change(binding.clone(), cx);
        store.update(cx, |store, _| {
            assert!(
                store.job.take().expect("invalidated test").cancel_requested,
                "{binding}"
            );
        });
    }
}

#[gpui::test]
async fn maven_build_settings_follow_the_reactor_and_trust(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({"threads":"1C"}), cx).await;
    assert!(
        store
            .update(cx, |store, cx| store.preview_input(root, cx))
            .is_none()
    );
    trust(&project, cx);
    let tree = store.read_with(cx, |store, _| store.get(root).expect("root").worktree);
    let nested = root.join("library");
    let set = |text: Option<&str>, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(
                            util::rel_path::RelPath::from_unix_str("library")
                                .expect("library")
                                .into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        text,
                        cx,
                    )
                    .expect("project Maven settings");
            });
        });
        advance(cx);
    };
    set(
        Some(
            r#"{"maven":{"threads":"2C","skip_tests":true,"home":"untrusted","auto_import":true}}"#,
        ),
        cx,
    );
    store.update(cx, |store, cx| {
        let child = store.preview_input(&nested, cx).expect("trusted child");
        assert_eq!(child.config.threads.as_deref(), Some("2C"));
        assert_eq!(child.config.skip_tests, Some(true));
        assert!(child.config.home.is_none() && child.config.auto_import.is_none());
        assert_eq!(
            store
                .preview_input(root, cx)
                .expect("trusted root")
                .config
                .threads
                .as_deref(),
            Some("1C")
        );
        assert!(store.running().is_none());
    });
    set(None, cx);
    store.update(cx, |store, cx| {
        let child = store.preview_input(&nested, cx).expect("trusted child");
        assert_eq!(child.config.threads.as_deref(), Some("1C"));
        assert_eq!(child.config.skip_tests, None);
    });
}

#[gpui::test]
async fn maven_editor_save_waits_for_explicit_reload(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({}), cx).await;
    trust(&project, cx);
    let path = project
        .read_with(cx, |project, cx| {
            project.find_project_path(root.join("pom.xml"), cx)
        })
        .expect("pom");
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path, cx))
        .await
        .expect("open pom");
    store.update(cx, |store, _| {
        let reactor = store.roots.get_mut(root).expect("root");
        reactor.model = Some(Arc::new(MavenModel {
            modules: Vec::new(),
            profiles: Vec::new(),
            graph: None,
        }));
        reactor.status = MavenStatus::Ready;
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "<project/>")], None, cx)
    });
    project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
        .expect("save");
    advance(cx);
    store.read_with(cx, |store, _| {
        let root = store.get(root).expect("reactor");
        assert!(root.stale);
        assert!(root.build.is_none());
        assert!(!store.should_import(&root.directory));
    });
}

#[gpui::test]
async fn maven_sync_all_rechecks_members_and_cancels_pending_roots(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({"auto_import":false}), cx).await;
    store.update(cx, |store, cx| {
        store.sync_all(false, cx);
        assert!(store.running().is_none() && store.queue.is_empty());
    });
    trust(&project, cx);
    store.update(cx, |store, cx| {
        for reactor in store.roots.values_mut() {
            reactor.model = Some(Arc::new(MavenModel {
                modules: Vec::new(),
                profiles: Vec::new(),
                graph: None,
            }));
            reactor.status = MavenStatus::Ready;
        }
        store.sync_all(true, cx);
        assert!(store.running().is_none());
        store.members.insert(root.join("library"));
        store.sync_all(false, cx);
        assert_eq!(store.running(), Some(root));
        assert_eq!(
            store.queue.keys().cloned().collect::<Vec<_>>(),
            [root.join("application")]
        );
        store.cancel(cx);
        assert!(store.queue.is_empty());
    });
    advance(cx);
    assert!(store.read_with(cx, |store, _| store.running().is_none()));
}

#[gpui::test]
async fn maven_selective_reload_and_link_state(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, fs) = workspace(root, json!({"auto_reload_external": true}), cx).await;
    trust(&project, cx);
    let pom = root.join("pom.xml");
    store.update(cx, |store, _| {
        let reactor = store.roots.get_mut(root).expect("reactor");
        assert_eq!(reactor.status, MavenStatus::Discovered);
        reactor.revision = 1;
        reactor.model = Some(Arc::new(MavenModel {
            modules: Vec::new(),
            profiles: Vec::new(),
            graph: None,
        }));
        reactor.status = MavenStatus::Ready;
        reactor.stale = true;
        reactor.external_change = true;
        assert!(store.should_import(root));
        store.roots.get_mut(root).expect("reactor").external_change = false;
        assert!(!store.should_import(root));
        store.config.auto_import = Some(true);
        assert!(store.should_import(root));
        store.config.auto_import = None;
    });
    fs.insert_file(pom, b"changed externally".to_vec()).await;
    cx.run_until_parked();
    store.read_with(cx, |store, _| assert!(store.should_import(root)));
    for field in ["ignored_projects", "unlinked_projects"] {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|settings, cx| {
                settings
                    .set_user_settings(&json!({"maven":{(field):[root]}}).to_string(), cx)
                    .result()
                    .expect("user settings");
            });
        });
        advance(cx);
        store.update(cx, |store, cx| {
            assert!(!store.should_import(root));
            assert_eq!(
                store.roots().count(),
                usize::from(field == "ignored_projects")
            );
            store.sync(root, cx);
            assert!(store.running().is_none());
        });
    }
}

#[gpui::test]
async fn maven_reset_profiles_only_resyncs_the_selected_project(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({"profiles":["dev","!ci"]}), cx).await;
    store.update(cx, |store, cx| {
        store.reset_profiles(root, cx);
        assert_eq!(store.get(root).expect("root").profiles.len(), 2);
        assert!(store.running().is_none());
    });
    trust(&project, cx);
    store.update(cx, |store, cx| {
        store.reset_profiles(root, cx);
        assert!(store.get(root).expect("root").profiles.is_empty());
        assert_eq!(store.running(), Some(root));
        assert_eq!(
            store
                .get(&root.join("library"))
                .expect("library")
                .profiles
                .len(),
            2
        );
        store.cancel(cx);
    });
    advance(cx);
}

#[gpui::test]
async fn maven_discovery_permission_and_removal(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, fs) =
        workspace(root, json!({"offline":true,"profiles":["dev","!ci"]}), cx).await;
    store.read_with(cx, |store, _| {
        assert_eq!(store.roots().count(), 3);
        let reactor = store.get(root).expect("root");
        assert_eq!(reactor.profiles.get("ci"), Some(&false));
        assert!(reactor.offline);
        assert_eq!(reactor.status, MavenStatus::Restricted);
        assert!(store.running().is_none());
    });
    store.update(cx, |store, cx| store.sync(root, cx));
    advance(cx);
    assert_eq!(
        store.read_with(cx, |store, _| store
            .get(root)
            .expect("reactor")
            .status
            .clone()),
        MavenStatus::Restricted
    );
    trust(&project, cx);
    store.update(cx, |store, cx| store.run(root, None, "verify -f other", cx));
    assert!(store.read_with(cx, |store, _| matches!(
        store.get(root).expect("root").status,
        MavenStatus::Failed(_)
    )));
    fs.insert_file(root.join("Main.java"), b" ".to_vec()).await;
    advance(cx);
    assert!(!store.read_with(cx, |store, _| store.get(root).expect("root").stale));
    fs.insert_file(root.join("library/pom.xml"), b"updated".to_vec())
        .await;
    advance(cx);
    assert!(store.read_with(cx, |store, _| store.get(root).expect("root").stale));
    let tree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("tree").read(cx).id()
    });
    project.update(cx, |project, cx| project.remove_worktree(tree, cx));
    advance(cx);
    assert_eq!(store.read_with(cx, |store, _| store.roots().count()), 0);
}

async fn wait_for_job(
    store: &Entity<MavenStore>,
    directory: &Path,
    cx: &mut TestAppContext,
) -> MavenStatus {
    let mut notifications = cx.notifications(store);
    while store.read_with(cx, |store, _| store.running().is_some()) {
        notifications.next().await.expect("Maven store");
    }
    store.read_with(cx, |store, _| {
        store.get(directory).expect("reactor").status.clone()
    })
}

fn count_tree(nodes: &[MavenDependency]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + count_tree(&node.children))
        .sum()
}

#[gpui::test]
#[ignore = "requires an explicitly selected isolated Maven reactor and offline repository"]
async fn maven_real_reactor(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let base = PathBuf::from(
        std::env::var_os("LUMA_MAVEN_FIXTURE").expect("absolute test fixture directory"),
    );
    let root = base.join("reactor");
    let config = json!({
        "auto_import":true,
        "offline":true,
        "settings":base.join("settings.xml"),
        "global_settings":base.join("global.xml"),
        "toolchains":base.join("toolchains.xml"),
        "global_toolchains":base.join("toolchains.xml"),
        "local_repository":base.join("repository"),
        "importer_java_home":std::env::var("LUMA_MAVEN_IMPORTER").expect("importer JDK"),
        "runner_java_home":std::env::var("LUMA_MAVEN_RUNNER").expect("runner JDK"),
    });
    let (project, store, _fs) = workspace(&root, config.clone(), cx).await;
    trust(&project, cx);
    let status = wait_for_job(&store, &root, cx).await;
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("reactor");
        assert_eq!(status, MavenStatus::Ready, "{:?}", reactor.console);
        assert!(reactor.version.is_some());
        assert_eq!(
            reactor.launcher.as_deref(),
            Some(if cfg!(windows) { "mvnw.cmd" } else { "mvnw" })
        );
        let model = reactor.model.as_ref().expect("model");
        assert_eq!(model.modules.len(), 3);
        let graph = model.graph.as_ref().expect("verbose reactor");
        assert_eq!(graph.iter(None).count(), 185);
        assert!((0..3).all(|module| graph.is_complete(module)));
        let web = model
            .modules
            .iter()
            .flat_map(|module| &module.dependencies)
            .find(|entry| {
                entry.coordinate == "org.springframework.boot:spring-boot-starter-web:2.7.1"
            })
            .expect("web");
        assert_eq!(
            web.declaration.as_deref(),
            Some("com.example:multi-module-application-complete:1.0.0")
        );
        assert_eq!(
            web.origin.as_deref(),
            Some("org.springframework.boot:spring-boot-dependencies:2.7.1")
        );
        assert_eq!(
            (web.declaration_line, web.origin_line),
            (Some(17), Some(2051))
        );
        assert_eq!(store.roots().count(), 1);
        assert!(
            reactor
                .java_version
                .as_ref()
                .is_some_and(|version| version.starts_with("17."))
        );
        assert!(
            model
                .modules
                .iter()
                .all(|module| module.managed.len() == 1145)
        );
        assert!(model.modules.iter().any(|module| {
            module
                .managed
                .iter()
                .any(|item| item.origin.as_deref() == Some("org.junit:junit-bom:5.8.2"))
        }));
        assert!(
            model
                .profiles
                .iter()
                .any(|p| p.id == "development" && p.active)
        );
        assert!(
            model
                .profiles
                .iter()
                .any(|p| p.id == "fixture-settings" && p.active)
        );
        assert!(model.modules.iter().any(|module| {
            module
                .dependencies
                .iter()
                .any(|d| d.exclusions.iter().any(|id| id.ends_with(":xmlunit-core")))
        }));
        assert_eq!(
            model
                .modules
                .iter()
                .map(|module| count_tree(&module.tree))
                .collect::<Vec<_>>(),
            [0, 46, 61]
        );
        println!(
            "importer {:?}, Maven {:?}, reactor revision {}",
            reactor.java_version, reactor.version, reactor.revision
        );
    });
    store.update(cx, |store, cx| {
        store.set_profile(&root, "integration", Some(true), cx)
    });
    assert_eq!(wait_for_job(&store, &root, cx).await, MavenStatus::Ready);
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("reactor");
        let model = reactor.model.as_ref().expect("model");
        assert_eq!(reactor.revision, 2);
        assert_eq!(
            model
                .modules
                .iter()
                .map(|module| count_tree(&module.tree))
                .collect::<Vec<_>>(),
            [1, 47, 62]
        );
        assert!(
            model
                .profiles
                .iter()
                .any(|p| p.id == "integration" && p.active)
        );
        assert!(
            !model
                .profiles
                .iter()
                .any(|p| p.id == "development" && p.active)
        );
    });
    store.update(cx, |store, cx| store.analyze_dependencies(&root, cx));
    let status = wait_for_job(&store, &root, cx).await;
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("reactor");
        assert_eq!(status, MavenStatus::Succeeded, "{:?}", reactor.console);
        let usage = reactor.usage.as_ref().expect("usage");
        assert!(!usage.has_evidence(0));
        assert_eq!(
            usage
                .get(2, "org.apache.commons:commons-lang3:3.12.0")
                .map(|finding| finding.usage),
            Some(usage::BytecodeUsage::PossiblyUnused)
        );
        assert!(
            usage
                .get(2, "org.springframework:spring-web:5.3.21")
                .is_some_and(|finding| finding
                    .classes
                    .iter()
                    .any(|class| class.ends_with(".GetMapping")))
        );
        assert!(
            reactor
                .runner_java_version
                .as_deref()
                .is_some_and(|version| version.starts_with("21."))
        );
    });
    store.update(cx, |store, cx| {
        store.run(&root, None, "not-a-lifecycle-phase", cx)
    });
    assert!(matches!(
        wait_for_job(&store, &root, cx).await,
        MavenStatus::Failed(_)
    ));
    let previous = store.read_with(cx, |store, _| {
        store
            .get(&root)
            .expect("root")
            .model
            .clone()
            .expect("import")
    });
    store.update(cx, |store, cx| {
        store.config.settings = Some(base.join("unavailable.xml").display().to_string());
        store.sync(&root, cx);
    });
    assert!(matches!(
        wait_for_job(&store, &root, cx).await,
        MavenStatus::Failed(_)
    ));
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("root");
        assert!(reactor.stale);
        assert!(Arc::ptr_eq(
            &previous,
            reactor.model.as_ref().expect("last valid model")
        ));
    });
    store.update(cx, |store, cx| {
        store.config.settings = config["settings"].as_str().map(str::to_owned);
        store.sync(&root, cx);
    });
    assert_eq!(wait_for_job(&store, &root, cx).await, MavenStatus::Ready);
    let plugin = "org.apache.maven.plugins:maven-dependency-plugin:3.8.1";
    store.update(cx, |store, cx| store.describe_plugin(&root, plugin, cx));
    assert_eq!(wait_for_job(&store, &root, cx).await, MavenStatus::Ready);
    store.read_with(cx, |store, _| {
        let model = store
            .get(&root)
            .expect("reactor")
            .model
            .as_ref()
            .expect("model");
        let descriptor = model
            .modules
            .iter()
            .flat_map(|module| &module.plugins)
            .find(|item| item.coordinate == plugin)
            .expect("Maven Dependency Plugin");
        assert_eq!(descriptor.goals.len(), 26);
        assert!(descriptor.goals.iter().any(|goal| goal == "tree"));
    });
    store.update(cx, |store, cx| {
        store.run(
            &root,
            Some("com.example:multi-module-application-complete".into()),
            "test",
            cx,
        )
    });
    let status = wait_for_job(&store, &root, cx).await;
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("reactor");
        assert_eq!(status, MavenStatus::Succeeded, "{:?}", reactor.console);
        assert!(
            reactor
                .java_version
                .as_ref()
                .is_some_and(|version| version.starts_with("21."))
        );
        assert!(
            reactor
                .console
                .iter()
                .any(|line| line.contains("BUILD SUCCESS"))
        );
        assert!(
            reactor
                .console
                .iter()
                .any(|line| line.contains("Tests run:"))
        );
        println!(
            "runner {:?}, successful test goal, {} console lines",
            reactor.java_version,
            reactor.console.len()
        );
    });
    if let Ok(home) = std::env::var("LUMA_MAVEN_HOME") {
        store.update(cx, |store, cx| {
            store.config.home = Some(home);
            store.config.use_wrapper = Some(false);
            store.sync(&root, cx);
        });
        assert_eq!(wait_for_job(&store, &root, cx).await, MavenStatus::Ready);
        store.read_with(cx, |store, _| {
            let reactor = store.get(&root).expect("Maven home");
            assert_eq!(
                reactor.launcher.as_deref(),
                Some(if cfg!(windows) { "mvn.cmd" } else { "mvn" })
            );
            let model = reactor.model.as_ref().expect("standalone import");
            assert_eq!(
                model
                    .modules
                    .iter()
                    .map(|module| count_tree(&module.tree))
                    .collect::<Vec<_>>(),
                [1, 47, 62]
            );
            println!(
                "Explicit Maven home {:?}, same reactor and dependency counts",
                reactor.version
            );
        });
    }
}

#[gpui::test]
async fn maven_unshare_requires_a_new_explicit_local_sync(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/shared-worktree"));
    let (project, store, _fs) = workspace(root, json!({}), cx).await;
    trust(&project, cx);
    project.update(cx, |project, cx| {
        project.client_state = crate::ProjectClientState::Shared { remote_id: 7 };
        cx.emit(Event::RemoteIdChanged(Some(7)));
    });
    advance(cx);
    assert!(!store.read_with(cx, |store, _| store.enabled()));
    store.update(cx, |store, _| store.config.auto_import = Some(true));
    project.update(cx, |project, cx| {
        project.client_state = crate::ProjectClientState::Local;
        cx.emit(Event::RemoteIdChanged(None));
    });
    advance(cx);
    store.read_with(cx, |store, _| {
        assert!(store.enabled());
        assert_eq!(
            store.get(root).expect("reactor").status,
            MavenStatus::Discovered
        );
        assert!(store.running().is_none());
    });
}

#[gpui::test]
#[ignore = "requires the isolated loopback Maven mirror and a fresh repository"]
async fn maven_private_mirror(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let base =
        PathBuf::from(std::env::var_os("LUMA_MAVEN_FIXTURE").expect("isolated test directory"));
    let authorized =
        std::env::var("LUMA_MIRROR_AUTHORIZED").expect("expected authorization") == "1";
    let root = base.join("reactor");
    let config = json!({
        "settings":base.join("settings.xml"),
        "global_settings":base.join("global.xml"),
        "toolchains":base.join("toolchains.xml"),
        "global_toolchains":base.join("toolchains.xml"),
        "local_repository":base.join("repository"),
        "importer_java_home":std::env::var("LUMA_MAVEN_IMPORTER").expect("importer JDK"),
        "runner_java_home":std::env::var("LUMA_MAVEN_RUNNER").expect("runner JDK"),
    });
    let (project, store, _fs) = workspace(&root, config, cx).await;
    trust(&project, cx);
    store.update(cx, |store, cx| store.sync(&root, cx));
    let status = wait_for_job(&store, &root, cx).await;
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("project");
        assert!(reactor.console.iter().all(|line| !line.contains("://")));
        if authorized {
            assert_eq!(status, MavenStatus::Ready);
            let model = reactor.model.as_ref().expect("successful import");
            assert_eq!(model.modules.len(), 3);
            assert_eq!(
                model
                    .modules
                    .iter()
                    .map(|module| count_tree(&module.tree))
                    .collect::<Vec<_>>(),
                [0, 46, 61]
            );
        } else {
            assert!(matches!(status, MavenStatus::Failed(_)));
            assert!(reactor.model.is_none());
        }
        println!("Model import {status:?}, revision {}", reactor.revision);
    });
    if authorized {
        store.update(cx, |store, cx| store.run(&root, None, "test", cx));
        assert_eq!(
            wait_for_job(&store, &root, cx).await,
            MavenStatus::Succeeded
        );
        assert!(store.read_with(cx, |store, _| {
            store
                .get(&root)
                .expect("reactor")
                .console
                .iter()
                .any(|line| line.contains("Tests run:"))
        }));
    }
}

#[test]
#[ignore = "requires the Maven CLI controls produced by the T07 offline fixture"]
fn maven_diamond_reports() -> anyhow::Result<()> {
    let base = PathBuf::from(std::env::var("LUMA_MAVEN_REPORTS")?);
    for (order, version, bom) in [
        ("diamond", "1.0", "first-bom"),
        ("reversed", "2.0", "second-bom"),
    ] {
        let read = |suffix: &str| std::fs::read_to_string(base.join(format!("{order}-{suffix}")));
        let effective=read("effective.xml")?.replacen("<project>",&format!("<project><groupId>fixture.graph</groupId><artifactId>{order}</artifactId><version>1.0</version>"),1);
        let model = model::parse_reports(&effective, &read("selected.json")?, "")?;
        let graph = graph::MavenDependencyGraph::parse(&model.modules, &read("verbose.txt")?)?;
        assert!(graph.is_complete(0));
        assert_eq!(graph.iter(None).count(), 19);
        let module = model.modules.first().expect("reactor");
        let mut conflicts = 0;
        for (id, node) in graph.iter(None) {
            if let graph::MavenResolution::Conflict(selected) = &node.resolution {
                conflicts += 1;
                let winner = node.winner.expect("Maven winner");
                let target = graph.node(winner).expect("winner");
                assert_eq!(
                    selected,
                    if node.coordinate.contains(":equal-depth:") {
                        version
                    } else {
                        "2.0"
                    }
                );
                assert_ne!(graph.path(id), graph.path(winner));
                assert_eq!(target.resolution, graph::MavenResolution::Selected);
                assert!(target.coordinate.ends_with(selected));
            }
            if node.coordinate.contains(":bom-choice:") {
                let managed = node
                    .managed
                    .and_then(|index| module.managed.get(index))
                    .expect("management");
                assert_eq!(managed.origin, Some(format!("fixture.graph:{bom}:1.0")));
            }
            assert!(!node.coordinate.contains(":excluded:"));
        }
        assert_eq!(conflicts, 2);
    }
    Ok(())
}

fn test_job(tree: WorktreeId, root: &Path) -> Job {
    Job {
        worktree: tree,
        directory: root.to_path_buf(),
        generation: 1,
        cancel: async_channel::bounded(1).0,
        cancel_requested: false,
        import: true,
        description: false,
        analyze: false,
        refresh_after_success: false,
        test_module: None,
        reload: None,
    }
}

#[gpui::test]
async fn maven_identity_and_cancel_survive_delayed_rediscovery(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, _) = workspace(root, json!({}), cx).await;
    trust(&project, cx);
    store.update(cx, |store, cx| {
        let tree = store.get(root).expect("reactor").worktree;
        store.job = Some(test_job(tree, root));
        store.cancel(cx);
        store.job = None;
        store.config.auto_import = Some(true);
        store.install_candidates(BTreeMap::from([(root.to_owned(), tree)]), cx);
        assert!(store.running().is_none());
        assert_eq!(
            store.get(root).expect("reactor").status,
            MavenStatus::Cancelled
        );
        store.config.auto_import = Some(false);
        store.job = Some(test_job(tree, root));
        store.install_candidates(
            BTreeMap::from([(root.to_owned(), WorktreeId::from_proto(900))]),
            cx,
        );
        assert!(store.job.as_ref().is_some_and(|job| job.cancel_requested));
        assert!(store.get(root).expect("replaced").model.is_none());
    });
}

#[gpui::test]
async fn maven_analyzer_uses_only_a_current_trusted_snapshot(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/example"));
    let (project, store, fs) = workspace(root, json!({}), cx).await;
    let model = Arc::new(MavenModel {
        modules: Vec::new(),
        profiles: Vec::new(),
        graph: None,
    });
    store.update(cx, |store, cx| {
        assert!(store.analyzer_repository(root, &model, cx).is_none());
        store.analyze_dependencies(root, cx);
        assert!(store.running().is_none());
    });
    trust(&project, cx);
    store.update(cx, |store, cx| {
        let reactor = store.roots.get_mut(root).expect("root");
        reactor.model = Some(model.clone());
        reactor.stale = false;
        reactor.usage = Some(Arc::default());
        assert!(store.analyzer_repository(root, &model, cx).is_some());
        assert!(
            store
                .analyzer_repository(root, &Arc::new((*model).clone()), cx)
                .is_none()
        );
    });
    fs.insert_file(root.join("Main.java"), b" ".to_vec()).await;
    advance(cx);
    store.update(cx, |store, cx| {
        assert!(store.get(root).expect("root").usage.is_none());
        assert!(store.analyzer_repository(root, &model, cx).is_some());
        assert!(store.running().is_none());
    });
    fs.insert_file(root.join("pom.xml"), b"changed".to_vec())
        .await;
    advance(cx);
    store.update(cx, |store, cx| {
        assert!(store.analyzer_repository(root, &model, cx).is_none())
    });
}

#[gpui::test]
async fn reactor_members_use_aggregation_directories_not_build_order(cx: &mut TestAppContext) {
    let root = Path::new(util::path!("/orders"));
    let (_project, store, _) = workspace(root, json!({}), cx).await;
    // The first aggregator owns library/application, not the independent /orders/application.
    let xml = format!(
        r#"<projects>
      <project><groupId>org.example</groupId><artifactId>library</artifactId><version>1</version>
        <modules><module>application</module></modules>
        <build><outputDirectory>{}/library/target/classes</outputDirectory></build>
      </project>
      <project><groupId>org.example</groupId><artifactId>orders</artifactId><version>1</version>
        <modules><module>library</module></modules>
        <build><outputDirectory>{}/target/classes</outputDirectory></build>
      </project>
    </projects>"#,
        root.display(),
        root.display()
    );
    let modules = model::parse_effective(&xml).expect("effective Maven report");
    store.update(cx, |store, _| {
        store.roots.get_mut(root).expect("reactor").model = Some(Arc::new(MavenModel {
            modules,
            profiles: vec![],
            graph: None,
        }));
        store.rebuild_members();
        assert_eq!(store.members, BTreeSet::from([root.join("library")]));
        let (parent, module) = store
            .target_for_pom(&root.join("library/pom.xml"))
            .expect("module");
        assert_eq!(parent.directory, root);
        assert_eq!(module.as_deref(), Some("org.example:library"));
        let (independent, module) = store
            .target_for_pom(&root.join("application/pom.xml"))
            .expect("separate project");
        assert_eq!(independent.directory, root.join("application"));
        assert!(module.is_none());
        assert!(store.target_for_pom(&root.join("target/pom.xml")).is_none());
    });
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the isolated, offline Spring Guides reactor in a fresh process per phase"]
async fn maven_real_snapshot(cx: &mut TestAppContext) {
    reactor_snapshot(cx).await.expect("Maven reopen");
}

#[cfg(target_os = "macos")]
async fn reactor_snapshot(cx: &mut TestAppContext) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    cx.executor().allow_parking();
    let base = PathBuf::from(std::env::var("LUMA_MAVEN_FIXTURE")?);
    ensure!(
        base.parent() == Some(Path::new("/private/tmp"))
            && base
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t21-reactor-"))
            && base.canonicalize()? == base
            && std::env::current_dir()? == base
            && paths::home_dir() == &base.join("home")
            && paths::temp_dir().starts_with(&base)
    );
    let root = base.join("reactor");
    let phase = std::env::var("LUMA_SNAPSHOT_PHASE")?;
    let config = json!({"maven":{
        "auto_import":false, "offline":true,
        "settings":base.join("settings.xml"),
        "global_settings":base.join("global.xml"),
        "toolchains":base.join("toolchains.xml"),
        "global_toolchains":base.join("toolchains.xml"),
        "local_repository":base.join("repository"),
        "importer_java_home":std::env::var("LUMA_MAVEN_IMPORTER")?,
        "runner_java_home":std::env::var("LUMA_MAVEN_RUNNER")?
    }});
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings
            .set_user_settings(&config.to_string(), cx)
            .result()
            .expect("Maven settings");
        cx.set_global(settings);
        cx.set_global(build_snapshot::TestCache(paths::temp_dir().clone()));
        trusted_worktrees::init(Default::default(), cx);
    });
    let project = Project::test_with_worktree_trust(
        fs::RealFs::new(None, cx.executor()),
        [root.as_path()],
        cx,
    )
    .await;
    let store = project.update(cx, |project, cx| project.maven(cx));
    advance(cx);
    store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("Discovered root");
        assert_eq!(reactor.status, MavenStatus::Restricted);
        assert!(reactor.snapshot.is_none() && reactor.model.is_none() && store.running().is_none());
    });
    trust(&project, cx);
    advance(cx);
    let snapshot = store.read_with(cx, |store, _| {
        let reactor = store.get(&root).expect("Trusted root");
        assert_eq!(reactor.status, MavenStatus::Discovered);
        assert!(store.running().is_none() && store.queue.is_empty() && reactor.build.is_none());
        assert!(reactor.model.is_none() && reactor.current_model().is_none());
        assert!(
            reactor.repository.is_none() && reactor.launcher.is_none() && reactor.version.is_none()
        );
        assert!(store.processing_models(reactor.worktree).is_empty() && store.members.is_empty());
        reactor.snapshot.clone()
    });
    match phase.as_str() {
        "import" => {
            ensure!(snapshot.is_none());
            store.update(cx, |store, cx| store.sync(&root, cx));
            let status = wait_for_job(&store, &root, cx).await;
            ensure!(
                status == MavenStatus::Ready,
                "Maven offline sync: {status:?}"
            );
            advance(cx);
            ensure!(
                store.read_with(cx, |store, _| store.get(&root).is_some_and(
                    |reactor| reactor.snapshot.is_none()
                        && reactor
                            .current_model()
                            .is_some_and(|m| m.modules.len() == 3)
                ))
            );
            ensure!(std::fs::read_dir(paths::temp_dir().join("build-models"))?.count() == 1);
            println!(
                "Maven imported a three-module Spring reactor and published one local snapshot"
            );
        }
        "resync" => {
            ensure!(snapshot.is_some());
            store.update(cx, |store, cx| store.sync(&root, cx));
            ensure!(wait_for_job(&store, &root, cx).await == MavenStatus::Ready);
            ensure!(store.read_with(cx, |store, _| {
                store
                    .target_for_pom(&root.join("library/pom.xml"))
                    .is_some_and(|(reactor, module)| {
                        reactor.directory == root
                            && !reactor.requires_sync()
                            && reactor.current_model().is_some()
                            && module.is_some()
                    })
            }));
            store.update(cx, |store, cx| store.run(&root, None, "validate", cx));
            ensure!(wait_for_job(&store, &root, cx).await == MavenStatus::Succeeded);
            println!("Maven explicit resync resolved the child owner and re-enabled validate");
        }
        "budget" => {
            let bytes = snapshot.context("Missing restored model")?.resident;
            ensure!(bytes > size_of::<build_snapshot::Restored>());
            let (loaded, empty) = store.update(cx, |store, _| {
                let loaded = store.available_memory();
                store.roots.get_mut(&root).expect("Reactor").snapshot = None;
                (loaded, store.available_memory())
            });
            ensure!(empty - loaded == bytes);
            for (limit, expected) in [(bytes - 1, 0), (bytes, 1)] {
                let lookup = store
                    .read_with(cx, |store, cx| store.lookups(cx).pop())
                    .context("Lookup")?;
                let (_, retained, left) =
                    cx.executor().spawn(async move { lookup.read(limit) }).await;
                ensure!(retained.len() == expected && left == limit - bytes * expected);
            }
            println!(
                "Maven retained structure: {bytes} bytes. No data accepted above workspace budget"
            );
        }
        "reopen" | "revoke" => {
            let snapshot = snapshot.context("No restored Maven data")?;
            ensure!(snapshot.root == root && snapshot.snapshot.modules.len() == 3);
            let application = snapshot
                .snapshot
                .modules
                .iter()
                .find(|module| module.directory == Path::new("application"))
                .context("Application module")?;
            ensure!(application.id == "com.example:multi-module-application-complete:1.0.0");
            ensure!(application.sources.iter().any(|entry| entry.test
                && !entry.resource
                && entry.directory == Path::new("application/src/test/java")));
            ensure!(
                application
                    .dependencies
                    .iter()
                    .any(|edge| edge.depth == Some(0)
                        && edge.requested.contains("spring-boot-starter-web"))
            );
            ensure!(
                application
                    .dependencies
                    .iter()
                    .any(|edge| edge.depth.is_some_and(|level| level >= 2))
            );
            store.update(cx, |store, cx| store.run(&root, None, "verify", cx));
            ensure!(store.read_with(cx, |store, _| {
                store.running().is_none()
                    && store.get(&root).is_some_and(|reactor| {
                        reactor.build.is_none() && reactor.snapshot.is_some()
                    })
            }));
            let (tree, trees) = project.read_with(cx, |p, cx| {
                (
                    p.find_project_path(&root, cx)
                        .expect("Worktree")
                        .worktree_id,
                    p.worktree_store(),
                )
            });
            if phase == "reopen" {
                let pom = project
                    .read_with(cx, |p, cx| {
                        p.find_project_path(&root.join("library/pom.xml"), cx)
                    })
                    .context("Library POM")?;
                let buffer = project.update(cx, |p, cx| p.open_buffer(pom, cx)).await?;
                buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
            } else {
                let trusted = cx
                    .update(|cx| TrustedWorktrees::try_get_global(cx))
                    .context("Trust service")?;
                trusted.update(cx, |trusted, cx| {
                    trusted.restrict(
                        trees.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    )
                });
            }
            advance(cx);
            ensure!(store.read_with(cx, |store, _| {
                store.running().is_none()
                    && store
                        .get(&root)
                        .is_some_and(|reactor| reactor.snapshot.is_none())
            }));
            println!(
                "Maven {phase}: read-only structure, source sets and dependencies. No command, compiler or retained data after invalidation"
            );
        }
        "changed" | "corrupt" | "new-child" => {
            ensure!(snapshot.is_none(), "Restored stale structure");
            println!("Maven {phase}: no data, no launcher");
        }
        _ => anyhow::bail!("Unexpected phase"),
    }
    Ok(())
}

#[gpui::test]
async fn maven_reopened_projects_keep_the_sync_requirement_after_edits(cx: &mut TestAppContext) {
    restored_root(cx).await.expect("Reopened Maven reactor");
}

async fn restored_root(cx: &mut TestAppContext) -> anyhow::Result<()> {
    use crate::build_snapshot::{BuildSnapshot, Module, Owner, Tool};
    use anyhow::{Context as _, ensure};
    cx.executor().allow_parking();
    let fixture = tempfile::tempdir()?;
    let base = util::paths::SanitizedPath::new(&fixture.path().canonicalize()?)
        .as_path()
        .to_owned();
    let root = base.join("root");
    let child = root.join("library");
    std::fs::create_dir_all(&child)?;
    let descriptors = [root.join("pom.xml"), child.join("pom.xml")];
    for pom in &descriptors {
        std::fs::write(pom, "<project/>")?;
    }
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings
            .set_user_settings(
                r#"{"maven":{"auto_import":false,"offline":true,"require_wrapper":true}}"#,
                cx,
            )
            .result()
            .expect("Local user settings");
        cx.set_global(settings);
        cx.set_global(build_snapshot::TestCache(base.join("local")));
        trusted_worktrees::init(Default::default(), cx);
    });
    let project = Project::test_with_worktree_trust(
        fs::RealFs::new(None, cx.executor()),
        [root.as_path()],
        cx,
    )
    .await;
    trust(&project, cx);
    let owner = project
        .read_with(cx, |project, cx| {
            Owner::capture(
                project,
                project.find_project_path(&root, cx)?.worktree_id,
                cx,
            )
        })
        .context("Trusted folder")?;
    let module = |name: &str, directory: &str| Module {
        name: name.to_owned(),
        id: format!("org.example:{name}:1"),
        build: "Maven".into(),
        directory: directory.into(),
        sources: Vec::new(),
        dependencies: Vec::new(),
    };
    let publication = owner
        .store(Tool::Maven, &root)?
        .inputs(descriptors)?
        .stage(BuildSnapshot::new(vec![
            module("sample", ""),
            module("library", "library"),
        ]))?;
    project.read_with(cx, |project, cx| publication.commit(project, cx));
    advance(cx);
    let store = project.update(cx, |project, cx| project.maven(cx));
    advance(cx);
    ensure!(store.read_with(cx, |store, _| {
        store
            .get(&root)
            .is_some_and(|reactor| reactor.snapshot.is_some())
    }));
    let blocked = |directory: &Path, generated: bool, cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            if generated {
                store.run_action(directory, None, MavenAction::GenerateSources, cx);
            } else {
                store.run(directory, None, "verify", cx);
            }
            let blocked = store.job.is_none();
            if !blocked {
                store.abort()
            }
            blocked
        })
    };
    let child_blocked = blocked(&child, true, cx);
    advance(cx);
    let path = project
        .read_with(cx, |p, cx| p.find_project_path(&child.join("pom.xml"), cx))
        .context("Child")?;
    let buffer = project.update(cx, |p, cx| p.open_buffer(path, cx)).await?;
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
    advance(cx);
    ensure!(store.read_with(cx, |store, _| {
        store
            .get(&root)
            .is_some_and(|reactor| reactor.snapshot.is_none())
    }));
    let root_blocked = blocked(&root, false, cx);
    advance(cx);
    ensure!(
        child_blocked && root_blocked,
        "Child action blocked: {child_blocked}, root goal blocked after edit: {root_blocked}"
    );
    let descriptor = root.join("pom.xml");
    std::fs::write(&descriptor, "<project>updated</project>")?;
    let mut refresh = project
        .read_with(cx, |p, cx| {
            let file = p.find_project_path(&descriptor, cx)?;
            Some(
                p.worktree_for_id(file.worktree_id, cx)?
                    .read(cx)
                    .as_local()?
                    .refresh_entries_for_paths(vec![file.path]),
            )
        })
        .context("Maven file listener")?;
    refresh.next().await;
    advance(cx);
    ensure!(store.read_with(cx, |store, _| {
        store
            .get(&root)
            .is_some_and(|root| root.stale && root.requires_sync())
    }));
    ensure!(
        blocked(&root, true, cx) && blocked(&child, false, cx),
        "External edit enabled a command"
    );
    store.update(cx, |store, cx| store.sync(&root, cx));
    ensure!(matches!(
        wait_for_job(&store, &root, cx).await,
        MavenStatus::Failed(_)
    ));
    ensure!(blocked(&root, false, cx), "Failed sync enabled goals");
    Ok(())
}
