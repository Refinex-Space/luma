use super::*;

use crate::{
    Project, ProjectPath,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use fs::FakeFs;
use gpui::{Entity, TestAppContext};
use lsp::{FakeLanguageServer, LanguageServer, LanguageServerBinary, LanguageServerId};
use parking_lot::Mutex;
use serde_json::{Value, json};
use settings::{SettingsStore, WorktreeId};
use std::time::Duration;
use url::Url;
use util::rel_path::RelPath;

#[test]
fn java_project_sdk_requires_an_explicit_default() {
    let home = std::env::temp_dir().join("jdk-17");
    let mut settings = serde_json::json!({"java":{"configuration":{"runtimes":[{"path":home}]}}});
    assert_eq!(jdt::default_sdk(&settings), None);
    settings["java"]["configuration"]["runtimes"][0]["default"] = true.into();
    assert_eq!(jdt::default_sdk(&settings), Some(home));
}

struct Server {
    client: Arc<LanguageServer>,
    fake: FakeLanguageServer,
    data: Arc<Mutex<Value>>,
    calls: Arc<Mutex<Vec<String>>>,
}

fn uri(path: &Path) -> String {
    Url::from_directory_path(path)
        .expect("absolute path")
        .to_string()
}

fn fixture(root: &Path) -> Value {
    let app = root.join("application");
    let library = root.join("library");
    let shared = root.join("external.jar");
    let settings = |directory: &Path, dependency: Option<Value>| {
        let mut entries = vec![
            json!({"kind":3,"path":directory.join("src/main/java"),"output":directory.join("out")}),
            json!({"kind":3,"path":directory.join("src/test/java"),"output":directory.join("test-out"),"attributes":{"test":"true"}}),
            json!({"kind":3,"path":directory.join("src/main/resources")}),
            json!({"kind":3,"path":directory.join("assets/extra")}),
            json!({"kind":3,"path":directory.join("generated-resources/test"),"attributes":{"test":"true"}}),
            json!({"kind":3,"path":directory.join("apt"),"attributes":{"m2e-apt":"true"}}),
            json!({"kind":1,"path":shared,"attributes":{"maven.scope":"compile"}}),
        ];
        entries.extend(dependency);
        json!({
            "org.eclipse.jdt.ls.core.classpathEntries":entries,
            "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature","org.eclipse.m2e.core.maven2Nature"],
            "org.eclipse.jdt.ls.core.outputPath":directory.join("out"),
            "org.eclipse.jdt.ls.core.vm.location":root.join("jdk-17"),
            "org.eclipse.jdt.core.compiler.source":"11",
            "org.eclipse.jdt.core.compiler.compliance":"11",
            "org.eclipse.jdt.core.compiler.codegen.targetPlatform":"11"
        })
    };
    json!({
        "root":root,
        "projects":[uri(&app), uri(&library)],
        "all":[uri(root),uri(&library),uri(&app)],
        "sourcePaths":{"status":true,"data":[
            {"path":app.join("src/main/java"),"projectName":"app"},
            {"path":library.join("src/main/java"),"projectName":"lib-complete"}
        ]},
        "entries":{
            (uri(&app)):settings(&app,Some(json!({"kind":2,"path":"/lib-complete","attributes":{"without_test_code":"true"}}))),
            (uri(&library)):settings(&library,None)
        }
    })
}

fn server(data: Value, id: usize, cx: &mut TestAppContext) -> Server {
    let (client, fake) = FakeLanguageServer::new(
        LanguageServerId(id),
        LanguageServerBinary {
            path: "jdtls".into(),
            arguments: vec![],
            env: None,
        },
        "jdtls".to_owned(),
        Default::default(),
        &mut cx.to_async(),
    );
    let data = Arc::new(Mutex::new(data));
    let calls = Arc::new(Mutex::new(Vec::new()));
    fake.set_request_handler::<lsp::request::ExecuteCommand, _, _>({
        let data = data.clone();
        let calls = calls.clone();
        move |params, cx| {
            calls.lock().push(params.command.clone());
            let mut data = data.lock();
            let timer = (params.command == "java.project.listSourcePaths")
                .then(|| data["delay_seconds"].as_u64())
                .flatten()
                .map(|seconds| cx.background_executor().timer(Duration::from_secs(seconds)));
            let response = match params.command.as_str() {
                "java.project.getAll" if params.arguments.is_empty() => {
                    let current = data["projects"].clone();
                    if let Some(next) = data.get_mut("nextProjects").map(Value::take)
                        && !next.is_null()
                    {
                        data["projects"] = next;
                    }
                    current
                }
                "java.project.getAll" => data["all"].clone(),
                "java.project.listSourcePaths" => data["sourcePaths"].clone(),
                "java.project.getSettings" => {
                    let uri = params
                        .arguments
                        .first()
                        .and_then(Value::as_str)
                        .expect("requested module");
                    let path = Url::parse(uri)
                        .expect("file URI")
                        .to_file_path()
                        .expect("local file");
                    let settings = data["entries"]
                        .as_object()
                        .expect("entries")
                        .iter()
                        .find(|(key, _)| {
                            Url::parse(key)
                                .ok()
                                .and_then(|url| url.to_file_path().ok())
                                .as_ref()
                                == Some(&path)
                        })
                        .map(|(_, settings)| settings.clone())
                        .unwrap_or(Value::Null);
                    settings
                }
                "java.project.resolveSourceAttachment" => data["attachment"].clone(),
                unexpected => panic!("Unexpected JDT command {unexpected}"),
            };
            async move {
                if let Some(timer) = timer {
                    timer.await;
                }
                Ok(Some(response))
            }
        }
    });
    Server {
        client: Arc::new(client),
        fake,
        data,
        calls,
    }
}

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
    });
}

async fn read(server: &Server, root: &Path) -> Result<JavaProjectSnapshot> {
    jdt::Import {
        progress: None,
        server: server.client.clone(),
        root: root.into(),
        revision: 1,
        previous: None,
        changed: None,
        deleted: Default::default(),
        default_sdk: None,
    }
    .run()
    .await
}

#[gpui::test]
async fn java_project_affected_sources_follow_dependency_direction_and_test_scope(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = std::env::temp_dir().join("java model");
    let server = server(fixture(&root), 1, cx);
    let snapshot = read(&server, &root).await.expect("import");
    let app = root.join("application/src/main/java/Controller.java");
    let test = root.join("application/src/test/java/ControllerTest.java");
    let other = root.join("application/src/test/java/SecondTest.java");
    let lib = root.join("library/src/main/java/Service.java");
    let generated = root.join("application/apt/Generated.java");
    let out = std::env::temp_dir().join("other/src/Service.java");
    let open = [
        app.clone(),
        test.clone(),
        other.clone(),
        lib.clone(),
        generated,
        out,
    ];
    let affected = |path: &Path| {
        snapshot.affected_java_sources(&BTreeSet::from([path.to_owned()]), open.iter())
    };
    assert_eq!(
        affected(&lib),
        BTreeSet::from([app.clone(), test.clone(), other.clone()])
    );
    assert_eq!(
        affected(&app),
        BTreeSet::from([test.clone(), other.clone()])
    );
    assert_eq!(affected(&test), BTreeSet::from([other]));
    let changes = BTreeSet::from([lib.clone()]);
    let impact = snapshot.java_source_impact(&changes);
    assert_eq!(impact(&app), JavaSourceImpact::Affected);
    assert_eq!(impact(&test), JavaSourceImpact::Affected);
    assert_eq!(impact(&lib), JavaSourceImpact::Independent);
    assert_eq!(
        impact(&root.join("unowned/src/App.java")),
        JavaSourceImpact::Unknown
    );
    let unknown = BTreeSet::from([root.join("unowned/Source.java")]);
    let impact = snapshot.java_source_impact(&unknown);
    assert_eq!(impact(&app), JavaSourceImpact::Unknown);
    assert_eq!(
        impact(&root.join("application/apt/Generated.java")),
        JavaSourceImpact::Independent
    );
}

#[gpui::test]
async fn java_project_uses_service_names_roots_scopes_and_outputs(cx: &mut TestAppContext) {
    init(cx);
    let root = std::env::temp_dir().join("java model");
    let server = server(fixture(&root), 1, cx);
    let snapshot = read(&server, &root).await.expect("import");
    let app = root.join("application");
    let lib = root.join("library");
    assert_eq!(snapshot.modules().len(), 3);
    assert_eq!(
        snapshot.parent(&app),
        Some((root.as_path(), JavaOrigin::Convention))
    );
    assert_eq!(
        snapshot.graph().dependencies(&app),
        Some(&BTreeSet::from([lib.clone()]))
    );
    assert_eq!(snapshot.graph().dependencies(&root), None);
    let module = snapshot.module(&app).expect("application");
    assert_eq!(module.kind, JavaProjectKind::Maven);
    assert_eq!(module.compiler.source.as_deref(), Some("11"));
    assert_eq!(module.compiler.vm_location, Some(root.join("jdk-17")));
    assert_eq!(snapshot.default_sdk, None);
    assert!(
        module
            .roots
            .iter()
            .any(|item| item.generated == Some(JavaOrigin::Jdt))
    );
    assert!(
        module
            .roots
            .iter()
            .any(|item| item.generated == Some(JavaOrigin::Convention)
                && item.test
                && item.kind == JavaRootKind::Resource)
    );
    assert!(
        module
            .dependencies
            .first()
            .expect("dependency")
            .without_test_code
    );
    assert_eq!(
        snapshot
            .owners(&app.join("test-out/p/Foo.class"))
            .first()
            .expect("class")
            .kind,
        JavaPathKind::Classes
    );
    assert_eq!(
        snapshot
            .owners(&root.join("external.jar/p/Foo.class"))
            .len(),
        2
    );
    assert_eq!(
        snapshot
            .owners(&root.join("external-sources.jar"))
            .first()
            .expect("content only")
            .kind,
        JavaPathKind::Content
    );
    assert_eq!(
        snapshot
            .package_for_directory(&app.join("src/main/java/a/b"))
            .as_deref(),
        Some("a.b")
    );
    assert_eq!(
        snapshot.package_for_directory(&app.join("assets/extra/foo")),
        None
    );
    assert_eq!(
        snapshot.package_for_directory(&app.join("src/main/resources/p")),
        None
    );
    assert_eq!(snapshot.package_directories(&app, "a.b").len(), 3);
    for (path, test, generated) in [
        ("src/main/java/p/C.java", false, false),
        ("src/test/java/p/C.java", true, false),
        ("apt/p/C.java", false, true),
    ] {
        let (owner, source) = snapshot.source_ownership(&app.join(path)).expect("module");
        let source = source.expect("source");
        assert_eq!(owner.directory, app);
        assert_eq!((source.test, source.generated.is_some()), (test, generated));
    }
    assert!(
        snapshot
            .source_ownership(&app.join("assets/extra/C.java"))
            .expect("owner")
            .1
            .is_none()
    );
    assert!(
        snapshot
            .source_ownership(&root.join("external.jar/p/Foo.class"))
            .is_none()
    );
    let mut conflicting = snapshot.clone();
    let module = Arc::make_mut(conflicting.modules.get_mut(&app).expect("app module"));
    let mut duplicate = module
        .roots
        .iter()
        .find(|root| root.path.ends_with("src/main/java"))
        .expect("main source")
        .clone();
    duplicate.test = true;
    module.roots.push(duplicate);
    assert!(
        conflicting
            .source_ownership(&app.join("src/main/java/p/C.java"))
            .expect("known module")
            .1
            .is_none()
    );
    assert!(snapshot.package_directories(&app, "../outside").is_empty());
    assert!(snapshot.owners(&app.join("../outside")).is_empty());
    assert!(jdt::local_path("file://elsewhere/outside", &root).is_none());
    let mut replacement = fixture(&root);
    replacement["sourcePaths"]["data"][1]["projectName"] = json!("app");
    *server.data.lock() = replacement;
    let snapshot = read(&server, &root).await.expect("duplicate names");
    assert_eq!(snapshot.unresolved_dependencies(&app), ["lib-complete"]);
}

fn settle(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
}

fn status(
    project: &Entity<Project>,
    tree: WorktreeId,
    cx: &mut TestAppContext,
) -> JavaImportStatus {
    project.read_with(cx, |project, _| {
        project.java_project(tree).expect("state").status().clone()
    })
}

fn snapshot(
    project: &Entity<Project>,
    tree: WorktreeId,
    cx: &mut TestAppContext,
) -> Arc<JavaProjectSnapshot> {
    project.read_with(cx, |project, _| {
        project
            .java_project(tree)
            .and_then(JavaProjectState::snapshot)
            .expect("snapshot")
            .clone()
    })
}

#[gpui::test]
async fn java_project_bound_navigation_and_unique_imports_are_distinct(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/workspace"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let primary = server(fixture(root), 1, cx);
    let additional = server(fixture(root), 2, cx);
    let id = primary.client.server_id();
    let tree = project.update(cx, |project, cx| {
        let tree = project
            .worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        for instance in [&primary, &additional] {
            project.attach_java_project(tree, instance.client.clone(), cx);
        }
        tree
    });
    settle(cx);
    let before = project.update(cx, |project, _| {
        assert_eq!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Ambiguous
        );
        for instance in [&primary, &additional] {
            let requested = instance.client.server_id();
            assert!(matches!(project.java_semantic_state(tree, Some(requested)),
                JavaSemanticState::Ready(version) if version.server == requested));
        }
        project
            .java_projects
            .remove_server(additional.client.server_id());
        let before = project.java_semantic_state(tree, None);
        assert_eq!(project.java_semantic_state(tree, Some(id)), before);
        project.java_projects.remove_server(id);
        assert_eq!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Untracked
        );
        before
    });
    let replacement = server(fixture(root), 1, cx);
    project.update(cx, |project, cx| {
        project.attach_java_project(tree, replacement.client.clone(), cx)
    });
    settle(cx);
    let after = project.read_with(cx, |project, _| project.java_semantic_state(tree, None));
    let (JavaSemanticState::Ready(previous), JavaSemanticState::Ready(current)) = (before, after)
    else {
        panic!("the original and replacement services must both finish importing")
    };
    assert_eq!(
        (previous.server, previous.import),
        (current.server, current.import)
    );
    assert_ne!(previous, current);
}

#[gpui::test]
async fn symbol_index_expires_a_replaced_java_session_with_the_same_server_id(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/workspace"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let primary = server(fixture(root), 1, cx);
    let tree = project.update(cx, |project, cx| {
        let id = project.worktrees(cx).next().expect("root").read(cx).id();
        project.attach_java_project(id, primary.client.clone(), cx);
        id
    });
    settle(cx);
    let index = cx.update(|cx| crate::symbol_index::SymbolIndex::shared(project.clone(), cx));
    settle(cx);
    let version = index.read_with(cx, |index, _| index.analysis_versions());
    assert!(project.read_with(cx, |project, cx| version.is_current(tree, project, cx)));
    let replacement = server(fixture(root), 1, cx);
    project.update(cx, |project, cx| {
        project
            .java_projects
            .remove_server(primary.client.server_id());
        project.attach_java_project(tree, replacement.client.clone(), cx);
    });
    settle(cx);
    settle(cx);
    project.read_with(cx, |project, cx| {
        assert!(matches!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        ));
        assert!(!version.is_current(tree, project, cx));
        assert!(
            index
                .read(cx)
                .analysis_versions()
                .is_current(tree, project, cx)
        );
    });
}

#[gpui::test]
async fn java_project_recovers_a_partial_generated_delivery(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/workspace"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let server = server(fixture(root), 1, cx);
    let id = server.client.server_id();
    let tree = project.update(cx, |project, cx| {
        let tree = project
            .worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        assert_eq!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Untracked
        );
        project.attach_java_project(tree, server.client.clone(), cx);
        tree
    });
    settle(cx);
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    let events = (0..513)
        .map(|index| lsp::FileEvent {
            uri: lsp::Uri::from_file_path(root.join(format!("application/apt/Type{index}.java")))
                .expect("file"),
            typ: lsp::FileChangeType::CHANGED,
        })
        .collect::<Vec<_>>();
    project.update(cx, |project, cx| {
        let state = project.java_projects.servers.get_mut(&id).expect("state");
        let mut batches = 0;
        let mut cache = generated::Cache::default();
        cache.insert(root.join("application/apt"), Default::default());
        let result = state.deliver_generated(cache, &events, |_| {
            batches += 1;
            ensure!(batches == 1, "second batch interrupted");
            Ok(())
        });
        assert!(result.is_err());
        assert!(state.generated_cache.is_empty());
        assert_eq!(state.generated_retry.len(), 513);
        assert_eq!(state.import_progress(), None);
        assert_eq!(
            project.java_semantic_state(tree, Some(id)),
            JavaSemanticState::Failed
        );
        project.refresh_java_project(tree, cx);
    });
    settle(cx);
    project.update(cx, |project, _| {
        assert_eq!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Loading
        );
        let state = project.java_projects.servers.get_mut(&id).expect("state");
        let mut delivered = 0;
        state
            .deliver_generated(Default::default(), &events, |params| {
                delivered += params.changes.len();
                Ok(())
            })
            .expect("retry");
        assert_eq!(delivered, 513);
        assert!(matches!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        ));
    });
}

#[gpui::test]
async fn java_project_updates_coalesce_and_revoke(cx: &mut TestAppContext) {
    init(cx);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let fs = FakeFs::new(cx.executor());
    let root = Path::new(util::path!("/workspace"));
    fs.insert_tree(
        root,
        json!({"pom.xml":"", "application":{"pom.xml":"","Main.java":""},"library":{"pom.xml":""}}),
    )
    .await;
    let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
    let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust"));
    let (tree, store) = project.read_with(cx, |project, cx| {
        (
            project.worktrees(cx).next().expect("tree").read(cx).id(),
            project.worktree_store(),
        )
    });
    let paths = collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
    trust.update(cx, |trusted, cx| trusted.trust(&store, paths.clone(), cx));
    let server = server(fixture(root), 1, cx);
    project.update(cx, |project, cx| {
        project.attach_java_project(tree, server.client.clone(), cx)
    });
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    let initial = snapshot(&project, tree, cx);
    let bound = |cx: &mut TestAppContext| {
        project.read_with(cx, |project, _| {
            project.java_semantic_state(tree, Some(server.client.server_id()))
        })
    };
    let first = bound(cx);
    assert!(matches!(first, JavaSemanticState::Ready(_)));
    assert_eq!(
        project.read_with(cx, |project, _| project
            .java_semantic_state(tree, Some(LanguageServerId(77)))),
        JavaSemanticState::Ambiguous
    );
    assert_eq!(
        server.calls.lock().as_slice(),
        [
            "java.project.getAll",
            "java.project.getAll",
            "java.project.listSourcePaths",
            "java.project.getSettings",
            "java.project.getSettings",
            "java.project.getAll"
        ]
    );
    let application = root.join("application");
    let library = root.join("library");
    let path = ProjectPath {
        worktree_id: tree,
        path: RelPath::new_test("application/Main.java")
            .into_owned()
            .into(),
    };
    assert_eq!(
        project.read_with(cx, |project, cx| project.java_project_hint(&path, cx)),
        Some(JavaProjectKind::Maven)
    );
    fs.insert_file(application.join("Main.java"), b" ".to_vec())
        .await;
    settle(cx);
    assert_eq!(
        server.calls.lock().as_slice(),
        [
            "java.project.getAll",
            "java.project.getAll",
            "java.project.listSourcePaths",
            "java.project.getSettings",
            "java.project.getSettings",
            "java.project.getAll"
        ]
    );
    fs.insert_file(application.join("pom.xml"), b"updated".to_vec())
        .await;
    settle(cx);
    assert_eq!(bound(cx), JavaSemanticState::AwaitingBuildSync);
    assert_eq!(
        status(&project, tree, cx),
        JavaImportStatus::AwaitingBuildSync
    );
    server
        .fake
        .notify::<store::ProjectEvent>(json!({"eventType":100,"data":uri(&library)}));
    settle(cx);
    assert_eq!(
        status(&project, tree, cx),
        JavaImportStatus::AwaitingBuildSync
    );
    let before_leaf = snapshot(&project, tree, cx);
    server.data.lock()["entries"][uri(&application)]["org.eclipse.jdt.core.compiler.source"] =
        json!("17");
    server.calls.lock().clear();
    for _ in 0..10 {
        server
            .fake
            .notify::<store::ProjectEvent>(json!({"eventType":100,"data":uri(&application)}));
    }
    settle(cx);
    let next = snapshot(&project, tree, cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    assert_eq!(
        next.module(&application)
            .expect("changed")
            .compiler
            .source
            .as_deref(),
        Some("17")
    );
    assert!(Arc::ptr_eq(
        before_leaf.modules.get(&library).expect("old"),
        next.modules.get(&library).expect("new")
    ));
    assert!(initial.revision < next.revision);
    assert_ne!(bound(cx), first);
    assert_eq!(server.calls.lock().as_slice(), ["java.project.getSettings"]);
    server.data.lock()["entries"][uri(&library)] = Value::Null;
    server
        .fake
        .notify::<store::ProjectEvent>(json!({"eventType":100,"data":uri(&library)}));
    settle(cx);
    assert!(matches!(
        status(&project, tree, cx),
        JavaImportStatus::Failed(_)
    ));
    assert!(Arc::ptr_eq(&snapshot(&project, tree, cx), &next));
    assert_eq!(bound(cx), JavaSemanticState::Failed);
    *server.data.lock() = fixture(root);
    server
        .fake
        .notify::<store::ServerStatus>(json!({"type":"Started"}));
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    trust.update(cx, |trusted, cx| {
        trusted.restrict(store.downgrade(), paths.clone(), cx)
    });
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Restricted);
    assert_eq!(bound(cx), JavaSemanticState::Restricted);
    assert!(project.read_with(cx, |project, _| {
        project
            .java_project(tree)
            .and_then(JavaProjectState::snapshot)
            .is_none()
    }));
    trust.update(cx, |trusted, cx| trusted.trust(&store, paths, cx));
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    trust.update(cx, |trusted, cx| trusted.clear_trusted_paths(cx));
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Restricted);
    project.update(cx, |project, cx| project.remove_worktree(tree, cx));
    settle(cx);
    assert!(project.read_with(cx, |project, _| project.java_project(tree).is_none()));
}

#[test]
fn java_project_trigger_file_preserves_explicit_settings() {
    let source = std::env::temp_dir().join("two words").join("Example.java");
    let mut options = None;
    set_trigger_file(&mut options, &source.with_extension("txt"));
    assert!(options.is_none());
    set_trigger_file(&mut options, &source);
    let original = options.clone();
    assert_eq!(
        options
            .as_ref()
            .and_then(|value| value.pointer("/triggerFiles/0"))
            .and_then(Value::as_str),
        Some(Url::from_file_path(&source).expect("source URI").as_str())
    );
    set_trigger_file(&mut options, &source.with_file_name("Other.java"));
    assert_eq!(options, original);
}

// JDT LS 1.62, m2e, Buildship and Gradle source sets, with local paths redacted
// and unrelated Maven libraries omitted. Eclipse project paths stay drive-less.
fn captured() -> Value {
    let mut text = include_str!("jdt_responses.json").to_owned();
    if cfg!(windows) {
        text = text
            .replace("file:/project", "file:///C:/project")
            .replace("\"/project", "\"C:/project")
            .replace("\"/sdk/", "\"C:/sdk/")
            .replace("\"/sandbox/", "\"C:/sandbox/");
    }
    serde_json::from_str(&text).expect("recorded project responses")
}

#[gpui::test]
async fn java_project_value_flow_follows_one_eclipse_project_reference(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let directories = ["util", "util/base", "util-rt"].map(|path| root.join(path));
    let projects = directories.each_ref().map(|path| uri(path));
    let mut sources = Vec::new();
    let mut settings = json!({});
    // Eclipse uses workspace names, including when the project is in a nested directory.
    for ((directory, name), dependency) in directories
        .iter()
        .zip(["util", "util-base", "util-rt"])
        .zip([Some("/util-base"), Some("/util-rt"), None])
    {
        let source = directory.join("src");
        sources.push(json!({"path": source, "projectName": name}));
        let mut entries = vec![json!({"kind":3,"path":source})];
        if let Some(path) = dependency {
            entries.push(json!({"kind":2, "path":path, "attributes":{}}));
        }
        settings[uri(directory)] = json!({
            "org.eclipse.jdt.ls.core.natureIds": ["org.eclipse.jdt.core.javanature"],
            "org.eclipse.jdt.ls.core.classpathEntries": entries
        });
    }
    let data = json!({
        "projects": projects, "all": projects,
        "sourcePaths": {"status": true, "data": sources}, "entries": settings
    });
    let server = server(data, 1, cx);
    let [util, base, runtime] = directories
        .each_ref()
        .map(|path| path.join("src/Util.java"));
    let snapshot = read(&server, root).await.expect("Eclipse import");
    assert!(snapshot.permits_value_flow(&util, &base));
    assert!(snapshot.permits_value_flow(&base, &runtime));
    assert!(!snapshot.permits_value_flow(&util, &runtime));
    assert!(!snapshot.permits_value_flow(&base, &util));
    assert!(!snapshot.permits_value_flow(&runtime, &base));

    server.data.lock()["sourcePaths"]["data"][2]["projectName"] = json!("util-base");
    let duplicate = read(&server, root).await.expect("ambiguous project name");
    assert!(!duplicate.permits_value_flow(&util, &base));
    assert!(!duplicate.permits_value_flow(&util, &runtime));
    assert!(!duplicate.permits_value_flow(&base, &runtime));

    server.data.lock()["sourcePaths"]["data"][2]["projectName"] = json!("renamed");
    let renamed = read(&server, root).await.expect("unresolved dependency");
    assert!(renamed.permits_value_flow(&util, &base));
    assert!(!renamed.permits_value_flow(&base, &runtime));
}

#[gpui::test]
async fn java_project_value_flow_checks_classpath_scope_and_test_visibility(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let app = root.join("application");
    let main = app.join("src/main/java/Main.java");
    let test = app.join("src/test/java/Check.java");
    let library = root.join("library/src/main/java/Library.java");
    let helper = root.join("library/src/test/java/Helper.java");
    let server = server(captured()["maven"].clone(), 1, cx);
    let snapshot = read(&server, root).await.expect("Maven import");
    assert!(snapshot.permits_value_flow(&main, &library));
    assert!(snapshot.permits_value_flow(&test, &main));
    assert!(!snapshot.permits_value_flow(&main, &test));
    assert!(snapshot.permits_value_flow(&test, &library));
    assert!(!snapshot.permits_value_flow(&test, &helper));

    let key = "org.eclipse.jdt.ls.core.classpathEntries";
    for (attributes, allow_main, allow_test) in [
        (json!({}), true, true),
        (json!({"maven.scope":"compile"}), true, true),
        (json!({"maven.scope":"provided"}), true, true),
        (json!({"gradle_scope":"main"}), true, true),
        (json!({"gradle_scope":"test"}), false, true),
        (json!({"gradle_scope":"testCompile"}), false, true),
        (json!({"gradle_scope":"testRuntime"}), false, false),
        (json!({"maven.scope":"test"}), false, true),
        (json!({"test":"true"}), false, true),
        (json!({"maven.scope":"runtime"}), false, false),
        (json!({"gradle_scope":"unknown"}), false, false),
    ] {
        {
            let mut data = server.data.lock();
            let reference = data["entries"]
                .as_object_mut()
                .expect("project settings")
                .values_mut()
                .filter_map(|settings| settings[key].as_array_mut())
                .flatten()
                .find(|entry| entry["kind"] == 2)
                .expect("reference");
            reference["attributes"] = attributes.clone();
        }
        let snapshot = read(&server, root)
            .await
            .expect("import dependency attributes");
        assert_eq!(
            snapshot.permits_value_flow(&main, &library),
            allow_main,
            "{attributes}"
        );
        assert_eq!(
            snapshot.permits_value_flow(&test, &library),
            allow_test,
            "{attributes}"
        );
        assert_eq!(
            snapshot.permits_value_flow(&test, &helper),
            allow_test,
            "{attributes}"
        );
        assert!(!snapshot.permits_value_flow(&main, &helper), "{attributes}");
    }

    let mut inconsistent = snapshot;
    let module = Arc::make_mut(inconsistent.modules.get_mut(&app).expect("app"));
    let mut reference = module
        .dependencies
        .first()
        .expect("project reference")
        .clone();
    reference.without_test_code = false;
    module.dependencies.push(reference);
    assert!(!inconsistent.permits_value_flow(&main, &library));
    assert!(!inconsistent.permits_value_flow(&test, &helper));
    Arc::make_mut(inconsistent.modules.get_mut(&app).expect("app"))
        .dependencies
        .clear();
    assert!(!inconsistent.permits_value_flow(&main, &library));
}

#[gpui::test]
async fn java_project_value_flow_requires_unambiguous_handwritten_java(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let cases = captured();
    let server = server(cases["gradle"].clone(), 1, cx);
    let app = root.join("app");
    let main = app.join("src/main/java/Main.java");
    let test = app.join("code/tests/Check.java");
    let library = root.join("library/src/main/java/Library.java");
    let imported = read(&server, root).await.expect("Gradle import");
    assert!(!imported.permits_value_flow(&test, &library));
    let snapshot = imported
        .with_gradle_source_sets(
            &serde_json::to_vec(&cases["gradle"]["sourceSets"]).expect("source sets"),
        )
        .expect("Gradle source sets");
    assert!(snapshot.permits_value_flow(&main, &library));
    assert!(snapshot.permits_value_flow(&test, &library));
    assert!(snapshot.permits_value_flow(&test, &app.join("src/test/java/Extra.java")));
    assert!(!snapshot.permits_value_flow(&main, &test));
    for path in [
        app.join("src/main/java/Main.class"),
        app.join("src/main/java/../Other.java"),
        app.join("build/generated/sources/demo/main/Generated.java"),
        app.join("src/main/resources/Resource.java"),
        app.join("assets/extra/Extra.java"),
        app.join("bin/main/Out.java"),
        app.join("Unknown.java"),
        PathBuf::from("app/src/main/java/Main.java"),
    ] {
        assert!(!snapshot.permits_value_flow(&main, &path), "{path:?}");
        assert!(!snapshot.permits_value_flow(&path, &main), "{path:?}");
    }
    let mut shared = snapshot.modules.clone();
    let mut duplicate = snapshot
        .module(&app)
        .expect("app")
        .roots
        .iter()
        .find(|source| main.starts_with(&source.path))
        .expect("main root")
        .clone();
    Arc::make_mut(shared.get_mut(&root.join("library")).expect("library"))
        .roots
        .push(duplicate.clone());
    let ambiguous = JavaProjectSnapshot::index(2, root.into(), None, shared);
    assert!(!ambiguous.permits_value_flow(&main, &library));
    assert!(!ambiguous.permits_value_flow(&test, &main));

    let mut conflicting = snapshot;
    Arc::make_mut(conflicting.modules.get_mut(&app).expect("app"))
        .roots
        .iter_mut()
        .find(|source| test.starts_with(&source.path))
        .expect("test root")
        .source_set = Some("custom".into());
    assert!(!conflicting.permits_value_flow(&test, &library));
    duplicate.test = true;
    Arc::make_mut(conflicting.modules.get_mut(&app).expect("app"))
        .roots
        .push(duplicate);
    assert!(!conflicting.permits_value_flow(&main, &library));
    assert!(!conflicting.permits_value_flow(&app.join("src/test/java/Test.java"), &main));
}

#[gpui::test]
async fn java_project_replays_plain_and_maven(cx: &mut TestAppContext) {
    init(cx);
    let cases = captured();
    let root = Path::new(util::path!("/project"));
    let plain = server(cases["plain"].clone(), 1, cx);
    let snapshot = read(&plain, root).await.expect("unmanaged folder");
    assert_eq!(snapshot.modules().len(), 1);
    assert_eq!(
        snapshot.module(root).expect("plain").kind,
        JavaProjectKind::Plain
    );
    assert_eq!(
        snapshot
            .package_for_directory(&root.join("src/java/org/apache"))
            .as_deref(),
        Some("org.apache")
    );
    let maven = server(cases["maven"].clone(), 2, cx);
    let snapshot = read(&maven, root).await.expect("Maven reactor");
    let app = root.join("application");
    assert_eq!(
        snapshot.module(&app).expect("application").kind,
        JavaProjectKind::Maven
    );
    assert_eq!(
        snapshot.graph().dependencies(&app),
        Some(&BTreeSet::from([root.join("library")]))
    );
    let module = snapshot.module(&app).expect("application");
    assert_eq!(module.compiler.target.as_deref(), Some("1.8"));
    assert_eq!(module.roots.len(), 6);
    assert_eq!(module.roots.iter().filter(|item| item.test).count(), 3);
    let jar = module
        .libraries
        .iter()
        .find(|library| library.binary.ends_with("spring-core-5.3.21.jar"))
        .expect("Spring Core");
    assert_eq!(snapshot.owners(&jar.binary).len(), 2);
}

#[gpui::test]
async fn java_project_replays_eclipse_and_gradle(cx: &mut TestAppContext) {
    init(cx);
    let cases = captured();
    let root = Path::new(util::path!("/project"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"src":{}})).await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("tree").read(cx).id()
    });
    let eclipse = server(cases["eclipse"].clone(), 1, cx);
    project.update(cx, |project, cx| {
        project.attach_java_project(tree, eclipse.client.clone(), cx)
    });
    settle(cx);
    assert_eq!(
        snapshot(&project, tree, cx)
            .module(root)
            .expect("module")
            .kind,
        JavaProjectKind::Eclipse
    );
    let class_uri = cases["eclipse"]["classUri"]
        .as_str()
        .expect("JDT navigation URI");
    let initial = snapshot(&project, tree, cx);
    let first = project.update(cx, |project, cx| {
        project.resolve_java_class(tree, root.into(), class_uri.to_owned(), cx)
    });
    let second = project.update(cx, |project, cx| {
        project.resolve_java_class(tree, root.into(), class_uri.to_owned(), cx)
    });
    let archive = first.await.expect("JDT attachment");
    assert_eq!(second.await.expect("concurrent lookup"), archive);
    let attached = snapshot(&project, tree, cx);
    assert!(Arc::ptr_eq(&initial.graph, &attached.graph));
    assert_eq!(initial.revision, attached.revision);
    project
        .update(cx, |project, cx| {
            project.resolve_java_class(tree, root.into(), class_uri.to_owned(), cx)
        })
        .await
        .expect("cached attachment");
    assert!(Arc::ptr_eq(&attached, &snapshot(&project, tree, cx)));
    assert_eq!(archive.binary, root.join("classes.jar"));
    assert_eq!(
        attached.resolve_source_path(
            &archive.binary,
            Path::new("/demo-eclipse/lib/a-sources.jar")
        ),
        root.join("lib/a-sources.jar"),
    );
    assert_eq!(archive.sources, Some(root.join("sources.jar")));
    assert_eq!(
        snapshot(&project, tree, cx)
            .owners(&root.join("sources.jar"))
            .first()
            .expect("attachment")
            .kind,
        JavaPathKind::LibrarySources
    );
    let gradle = server(cases["gradle"].clone(), 2, cx);
    project.update(cx, |project, cx| {
        project.attach_java_project(tree, gradle.client.clone(), cx)
    });
    settle(cx);
    assert!(project.read_with(cx, |project, _| project.java_project(tree).is_none()));
    project.update(cx, |project, _| {
        project.java_projects.remove_server(LanguageServerId(1))
    });
    project.update(cx, |project, cx| {
        project.java_runtime_changed(LanguageServerId(2), Some(root.join("sdk")), cx)
    });
    settle(cx);
    let original = snapshot(&project, tree, cx);
    assert_eq!(original.default_sdk, Some(root.join("sdk")));
    let app = root.join("app");
    assert_eq!(
        original.module(&app).expect("app").name.as_deref(),
        Some("consumer")
    );
    assert_eq!(
        original.graph().dependencies(&app),
        Some(&BTreeSet::from([root.join("library")]))
    );
    assert_eq!(
        original
            .module(&app)
            .expect("app")
            .compiler
            .source
            .as_deref(),
        Some("25")
    );
    assert_eq!(
        original
            .module(&root.join("library"))
            .expect("lib")
            .compiler
            .source
            .as_deref(),
        Some("17")
    );
    assert_eq!(
        original.package_for_directory(&app.join("new/refresh/a")),
        None
    );
    let data = serde_json::to_vec(&cases["gradle"]["sourceSets"]).expect("source set output");
    project
        .update(cx, |project, cx| {
            project.apply_java_gradle_source_sets(tree, original.clone(), data.clone(), cx)
        })
        .await
        .expect("supplement");
    let updated = snapshot(&project, tree, cx);
    assert_eq!(updated.parent(&app), Some((root, JavaOrigin::Build)));
    assert_eq!(
        updated
            .package_for_directory(&app.join("new/refresh/a"))
            .as_deref(),
        Some("a")
    );
    let assets = updated
        .module(&app)
        .expect("app")
        .roots
        .iter()
        .find(|item| item.path.ends_with("assets/tests"))
        .expect("test resources");
    assert_eq!(assets.kind, JavaRootKind::Resource);
    assert_eq!(assets.kind_origin, JavaOrigin::Build);
    assert!(assets.test);
    assert_eq!(assets.output, Some(app.join("bin/test")));
    assert!(
        project
            .update(cx, |project, cx| project
                .apply_java_gradle_source_sets(tree, original, data, cx))
            .await
            .is_err()
    );
    let mut invalid = cases["gradle"]["sourceSets"].clone();
    invalid[1]["directory"] = json!(root.join("../outside"));
    assert!(
        updated
            .with_gradle_source_sets(&serde_json::to_vec(&invalid).expect("bad input"))
            .is_err()
    );
}

#[gpui::test]
async fn java_project_recovery_rejects_unchanged_data_without_server_confirmation(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let service = server(fixture(root), 1, cx);
    let previous = Arc::new(read(&service, root).await.expect("old model"));
    let request = || jdt::Import {
        progress: None,
        server: service.client.clone(),
        root: root.into(),
        revision: previous.revision + 1,
        previous: Some(previous.clone()),
        changed: None,
        deleted: Default::default(),
        default_sdk: None,
    };
    let required = BTreeSet::from([root.join("application"), root.join("library")]);
    assert!(
        request().recover(&required, false).await.is_err(),
        "local generation is not an acknowledgement"
    );
    let acknowledged = request()
        .recover(&required, true)
        .await
        .expect("same data after JDT classpath event");
    assert_eq!(acknowledged.modules, previous.modules);
    service.data.lock()["entries"][uri(&root.join("library"))]["org.eclipse.jdt.core.compiler.source"] =
        json!("17");
    let updated = request()
        .recover(&required, false)
        .await
        .expect("changed model");
    assert_eq!(
        updated
            .module(&root.join("library"))
            .expect("library")
            .compiler
            .source
            .as_deref(),
        Some("17")
    );
}

#[gpui::test]
async fn java_project_recovery_requires_all_source_modules_and_stable_membership(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let service = server(fixture(root), 1, cx);
    let app = root.join("application");
    let library = root.join("library");
    let required = BTreeSet::from([app.clone(), library.clone()]);
    let request = || jdt::Import {
        progress: None,
        server: service.client.clone(),
        root: root.into(),
        revision: 1,
        previous: None,
        changed: None,
        deleted: Default::default(),
        default_sdk: None,
    };
    service.data.lock()["projects"] = json!([uri(&library)]);
    assert!(request().recover(&required, false).await.is_err());
    service.data.lock()["nextProjects"] = json!([uri(&app), uri(&library)]);
    assert!(
        request()
            .recover(&BTreeSet::from([library.clone()]), false)
            .await
            .is_err()
    );
    let full = request()
        .recover(&required, false)
        .await
        .expect("both Java modules");
    assert_eq!(full.modules().len(), 3);
    assert!(full.module(&app).is_some());
    assert!(full.module(&library).is_some());
    assert_eq!(
        full.module(root).expect("parent").kind,
        JavaProjectKind::Container
    );
    service.data.lock()["nextProjects"] = json!([uri(&app)]);
    assert!(request().recover(&required, false).await.is_err());
}

#[gpui::test]
async fn java_project_import_waits_for_authoritative_removal(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("tree").read(cx).id()
    });
    let empty = json!({"all":[],"projects":[]});
    let server = server(empty.clone(), 1, cx);
    project.update(cx, |project, cx| {
        project.attach_java_project(tree, server.client.clone(), cx)
    });
    settle(cx);
    assert!(matches!(
        status(&project, tree, cx),
        JavaImportStatus::Failed(_)
    ));
    *server.data.lock() = fixture(root);
    server
        .fake
        .notify::<store::ServerStatus>(json!({"type":"Started"}));
    settle(cx);
    let initial = snapshot(&project, tree, cx);
    server.data.lock()["all"] = json!([uri(root)]);
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    settle(cx);
    assert!(Arc::ptr_eq(&initial, &snapshot(&project, tree, cx)));
    let mut partial = fixture(root);
    partial["projects"] = json!([uri(&root.join("library"))]);
    *server.data.lock() = partial;
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    settle(cx);
    assert!(Arc::ptr_eq(&initial, &snapshot(&project, tree, cx)));
    *server.data.lock() = empty.clone();
    server.fake.notify::<store::ProjectEvent>(
        json!({"eventType":210,"data":[uri(&root.join("application"))]}),
    );
    settle(cx);
    assert!(Arc::ptr_eq(&initial, &snapshot(&project, tree, cx)));
    *server.data.lock() = empty;
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    settle(cx);
    assert!(Arc::ptr_eq(&initial, &snapshot(&project, tree, cx)));
    server
        .fake
        .notify::<store::ProjectEvent>(json!({"eventType":210,"data":[uri(root)]}));
    settle(cx);
    assert_eq!(snapshot(&project, tree, cx).modules().len(), 0);
}

#[gpui::test]
async fn annotation_processing_replaces_gradle_roots_and_preserves_handwritten_packages(
    cx: &mut TestAppContext,
) {
    verify_annotation_processing_replaces_gradle_roots_and_preserves_handwritten_packages(cx)
        .await
        .expect("annotation processing model");
}

async fn verify_annotation_processing_replaces_gradle_roots_and_preserves_handwritten_packages(
    cx: &mut TestAppContext,
) -> Result<()> {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let app = root.join("app");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        json!({"app":{
            "src":{"main":{"java":{}}},
            "aptA":{"sample":{"Mapper.java":"class Mapper {}"}},
            "aptB":{"sample":{"Mapper.java":"class Mapper {}"}}
        }}),
    )
    .await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |p, cx| {
        p.worktrees(cx).next().expect("worktree").read(cx).id()
    });
    let data = captured();
    let jdt = server(data["gradle"].clone(), 1, cx);
    project.update(cx, |p, cx| {
        p.attach_java_project(tree, jdt.client.clone(), cx)
    });
    settle(cx);
    let update = |generated: &str, mode: &str, cx: &mut TestAppContext| {
        let data = json!([{"directory":app,"roots":[{"path":app.join("src/main/java"),"kind":"Source","sourceSet":"main","test":false}],
            "annotationProcessing":[{"sourceSet":"main","test":false,"procMode":mode,"generated":app.join(generated),
            "path":["org.mapstruct:mapstruct-processor:1.6.3"],"providers":["org.mapstruct.ap.MappingProcessor"],"compiler":25}]}]);
        let base = snapshot(&project, tree, cx);
        project.update(cx, |p, cx| {
            p.apply_java_gradle_source_sets(tree, base, data.to_string().into_bytes(), cx)
        })
    };
    update("aptA", "full", cx).await?;
    let java = |path: &str| app.join(path).join("sample/Mapper.java");
    assert!(project.read_with(cx, |p, _| p.is_generated_java(&java("aptA"))));
    let check_scope = |candidate: &str, allowed: bool, cx: &TestAppContext| {
        project.read_with(cx, |project, cx| {
            let path = project
                .project_path_for_absolute_path(&java(candidate), cx)
                .expect("mapped source");
            let visible = crate::symbol_index::source_scope(project, tree, cx).expect("local root");
            assert_eq!(
                visible(&path),
                allowed,
                "background visibility of {candidate}"
            );
            assert_eq!(
                crate::symbol_index::can_inspect_source(project, &path, false, cx),
                allowed
            );
        });
    };
    check_scope("aptA", false, cx);
    check_scope("aptB", true, cx);
    let imported = snapshot(&project, tree, cx);
    assert_eq!(
        imported
            .annotation_processing(&app)
            .first()
            .and_then(|s| s.compiler),
        Some(25)
    );
    assert_eq!(
        imported
            .package_for_directory(&app.join("aptA/sample"))
            .as_deref(),
        Some("sample")
    );
    update("aptB", "only", cx).await?;
    assert!(!project.read_with(cx, |p, _| p.is_generated_java(&java("aptA"))));
    assert!(project.read_with(cx, |p, _| p.is_generated_java(&java("aptB"))));
    check_scope("aptA", true, cx);
    check_scope("aptB", false, cx);
    update("aptB", "none", cx).await?;
    assert!(!project.read_with(cx, |p, _| p.is_generated_java(&java("aptB"))));
    update("src/main/java/com/generated", "full", cx).await?;
    assert!(!project.read_with(cx, |p, _| {
        p.is_generated_java(&java("src/main/java/com/generated"))
    }));
    assert!(
        snapshot(&project, tree, cx)
            .annotation_processing(&app)
            .iter()
            .all(|s| s.incomplete)
    );
    assert!(update("../other", "full", cx).await.is_err());
    Ok(())
}

#[gpui::test]
async fn annotation_processing_excludes_ambiguous_and_overlapping_jdt_roots(
    cx: &mut TestAppContext,
) {
    verify_annotation_processing_excludes_ambiguous_and_overlapping_jdt_roots(cx)
        .await
        .expect("annotation processing model");
}

async fn verify_annotation_processing_excludes_ambiguous_and_overlapping_jdt_roots(
    cx: &mut TestAppContext,
) -> Result<()> {
    init(cx);
    let root = Path::new(util::path!("/workspace"));
    let mut data = fixture(root);
    let app = root.join("application");
    let entries = data["entries"][uri(&app)]["org.eclipse.jdt.ls.core.classpathEntries"]
        .as_array_mut()
        .expect("entries");
    for path in [
        app.join("src"),
        app.join("src/main/java"),
        root.join("library/src/main/java"),
        root.to_owned(),
    ] {
        entries.push(json!({"kind":3,"path":path,"attributes":{"m2e-apt":"true"}}));
    }
    let jdt = server(data, 5, cx);
    let model = read(&jdt, root).await?;
    assert!(
        model
            .generated_java_root(&app.join("src/main/java/Foo.java"))
            .is_none()
    );
    assert!(
        model
            .generated_java_root(&root.join("library/src/main/java/Foo.java"))
            .is_none()
    );
    assert_eq!(
        model.generated_roots(),
        BTreeSet::from([app.join("apt"), root.join("library/apt")])
    );
    Ok(())
}

#[gpui::test]
async fn annotation_processing_maven_sync_replaces_stale_profiles(cx: &mut TestAppContext) {
    verify_annotation_processing_maven_sync_replaces_stale_profiles(cx)
        .await
        .expect("annotation processing model");
}

async fn verify_annotation_processing_maven_sync_replaces_stale_profiles(
    cx: &mut TestAppContext,
) -> Result<()> {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let app = root.join("application");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        json!({"application":{"pom.xml":"","src":{"main":{"java":{}}}}}),
    )
    .await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |p, cx| {
        p.worktrees(cx).next().expect("worktree").read(cx).id()
    });
    let mut captured = fixture(root);
    captured["entries"][uri(&app)]["org.eclipse.jdt.ls.core.classpathEntries"]
        .as_array_mut()
        .expect("entries")
        .push(json!({"kind":3,"path":app.join("target/generated-sources/process")}));
    let jdt = server(captured, 1, cx);
    project.update(cx, |p, cx| {
        p.attach_java_project(tree, jdt.client.clone(), cx)
    });
    settle(cx);
    let apply = |directory: &str, cx: &mut TestAppContext| {
        let base = app.to_string_lossy();
        let model = format!(
            r#"<project><groupId>example</groupId><artifactId>sample</artifactId><version>1</version>
        <build><directory>{base}/target</directory><sourceDirectory>{base}/src/main/java</sourceDirectory>
        <plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version>
        <configuration><generatedSourcesDirectory>{base}/{directory}</generatedSourcesDirectory>
        <annotationProcessorPaths><path><groupId>org.mapstruct</groupId><artifactId>mapstruct-processor</artifactId><version>1.6.3</version></path></annotationProcessorPaths>
        </configuration></plugin></plugins></build></project>"#
        );
        project.update(cx, |p, cx| p.apply_processing_fixture(tree, &model, cx))
    };
    let maven = project.update(cx, |p, cx| p.maven(cx));
    settle(cx);
    apply("derivedA", cx)?;
    settle(cx);
    let first = app.join("derivedA/sample/Mapper.java");
    assert!(
        project.read_with(cx, |p, _| p.is_generated_java(&first)),
        "First import missing: {:?}",
        snapshot(&project, tree, cx).annotation_processing(&app)
    );
    maven.update(cx, |m, cx| m.fail_processing_fixture(&app, cx));
    settle(cx);
    assert!(project.read_with(cx, |p, _| p.is_generated_java(&first)));
    apply("derivedB", cx)?;
    settle(cx);
    assert!(!project.read_with(cx, |p, _| p.is_generated_java(&first)));
    assert!(project.read_with(cx, |p, _| {
        p.is_generated_java(&app.join("derivedB/sample/Mapper.java"))
    }));
    let convention = app.join("target/generated-sources/process/sample/Mapper.java");
    assert!(!project.read_with(cx, |p, _| p.is_generated_java(&convention)));
    apply("target/generated-sources/process", cx)?;
    settle(cx);
    project.update(cx, |p, cx| {
        assert!(p.is_generated_java(&convention));
        p.suspend_generated_java(cx);
        let maven = p.maven.take();
        p.java_processing_changed(tree, cx);
        assert!(
            p.is_generated_java(&convention),
            "Clearing the shared Maven model must retain prior proof"
        );
        p.maven = maven;
    });
    apply("derivedC", cx)?;
    settle(cx);
    assert!(!project.read_with(cx, |p, _| p.is_generated_java(&convention)));
    Ok(())
}

#[gpui::test]
async fn java_project_cold_import_rejects_membership_changes_before_publication(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let mut data = fixture(root);
    data["nextProjects"] = json!([uri(&root.join("library"))]);
    let service = server(data, 1, cx);
    assert!(
        read(&service, root).await.is_err(),
        "a module disappeared while classpaths were loading"
    );
}

#[gpui::test]
async fn java_project_slow_source_roots_wait_without_restarting_and_eventually_timeout(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |p, cx| {
        p.worktrees(cx).next().expect("tree").read(cx).id()
    });
    let mut data = fixture(root);
    data["delay_seconds"] = json!(50);
    let service = server(data, 1, cx);
    project.update(cx, |p, cx| {
        p.attach_java_project(tree, service.client.clone(), cx)
    });
    settle(cx);
    cx.executor().advance_clock(Duration::from_secs(40));
    cx.run_until_parked();
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Loading);
    assert_eq!(
        project.read_with(cx, |p, _| p
            .java_project(tree)
            .and_then(JavaProjectState::import_progress)),
        Some(JavaImportProgress::SourceRoots { modules: 2 })
    );
    cx.executor().advance_clock(Duration::from_secs(11));
    cx.run_until_parked();
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    let initial = snapshot(&project, tree, cx);
    assert_eq!(
        service
            .calls
            .lock()
            .iter()
            .filter(|command| *command == "java.project.listSourcePaths")
            .count(),
        1
    );
    service.data.lock()["delay_seconds"] = json!(130);
    project.update(cx, |p, cx| p.refresh_java_project(tree, cx));
    settle(cx);
    cx.executor().advance_clock(Duration::from_secs(121));
    cx.run_until_parked();
    assert!(
        matches!(status(&project, tree, cx), JavaImportStatus::Failed(ref error) if error.contains("timed out"))
    );
    assert!(Arc::ptr_eq(&initial, &snapshot(&project, tree, cx)));
    service.data.lock()["delay_seconds"] = Value::Null;
    project.update(cx, |p, cx| p.refresh_java_project(tree, cx));
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    let updated = snapshot(&project, tree, cx);
    assert!(updated.revision > initial.revision);
    cx.executor().advance_clock(Duration::from_secs(20));
    cx.run_until_parked();
    assert!(Arc::ptr_eq(&updated, &snapshot(&project, tree, cx)));
}

#[gpui::test]
async fn java_project_retains_confirmed_deletion_across_failed_import(cx: &mut TestAppContext) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |p, cx| {
        p.worktrees(cx).next().expect("tree").read(cx).id()
    });
    let service = server(fixture(root), 1, cx);
    project.update(cx, |p, cx| {
        p.attach_java_project(tree, service.client.clone(), cx)
    });
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    service.data.lock()["projects"] = json!([uri(&root.join("library"))]);
    service.data.lock()["sourcePaths"]["status"] = json!(false);
    service.fake.notify::<store::ProjectEvent>(
        json!({"eventType":210,"data":[uri(&root.join("application"))]}),
    );
    settle(cx);
    assert!(matches!(
        status(&project, tree, cx),
        JavaImportStatus::Failed(_)
    ));
    service.data.lock()["sourcePaths"]["status"] = json!(true);
    // JDT can send the deletion before its directory queries catch up.
    service.data.lock()["projects"] = fixture(root)["projects"].clone();
    project.update(cx, |p, cx| p.refresh_java_project(tree, cx));
    settle(cx);
    assert!(
        matches!(status(&project, tree, cx), JavaImportStatus::Failed(_)),
        "a stale list must not acknowledge removal"
    );
    service.data.lock()["projects"] = json!([uri(&root.join("library"))]);
    project.update(cx, |p, cx| p.refresh_java_project(tree, cx));
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    assert!(
        snapshot(&project, tree, cx)
            .module(&root.join("application"))
            .is_none()
    );
    *service.data.lock() = fixture(root);
    service.fake.notify::<store::ProjectEvent>(
        json!({"eventType":200,"data":[uri(&root.join("application"))]}),
    );
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    service
        .fake
        .notify::<store::ProjectEvent>(json!({"eventType":210,"data":[uri(root)]}));
    settle(cx);
    assert!(matches!(
        status(&project, tree, cx),
        JavaImportStatus::Failed(_)
    ));
    service.data.lock()["projects"] = json!([uri(&root.join("application"))]);
    service.fake.notify::<store::ProjectEvent>(
        json!({"eventType":200,"data":[uri(&root.join("application"))]}),
    );
    settle(cx);
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    assert!(
        snapshot(&project, tree, cx)
            .module(&root.join("library"))
            .is_none()
    );
}

#[gpui::test]
async fn java_project_ignores_unrelated_module_notifications_during_cold_import(
    cx: &mut TestAppContext,
) {
    init(cx);
    let root = Path::new(util::path!("/project"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"pom.xml":""})).await;
    let project = Project::test(fs, [root], cx).await;
    let tree = project.read_with(cx, |p, cx| {
        p.worktrees(cx).next().expect("tree").read(cx).id()
    });
    let mut data = fixture(root);
    data["delay_seconds"] = json!(50);
    let service = server(data, 1, cx);
    project.update(cx, |p, cx| {
        p.attach_java_project(tree, service.client.clone(), cx)
    });
    settle(cx);
    for kind in [200, 210] {
        service.fake.notify::<store::ProjectEvent>(
            json!({"eventType":kind,"data":[uri(Path::new(util::path!("/other")))]}),
        );
        settle(cx);
    }
    cx.executor().advance_clock(Duration::from_secs(51));
    cx.run_until_parked();
    assert_eq!(status(&project, tree, cx), JavaImportStatus::Ready);
    assert_eq!(
        service
            .calls
            .lock()
            .iter()
            .filter(|name| *name == "java.project.listSourcePaths")
            .count(),
        1
    );
}
