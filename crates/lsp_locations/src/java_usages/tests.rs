use super::*;
use editor::test::editor_lsp_test_context::EditorLspTestContext;
use gpui::TestAppContext;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use project::{
    java_project::JavaImportStatus,
    trusted_worktrees::{self, PathTrust},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const CLASS_URI: &str = "jdt://contents/classes.jar/org.example/Factory.java?=project/classes.jar%3Corg.example%28Factory.class";

struct ProjectEvent;

impl lsp::notification::Notification for ProjectEvent {
    type Params = lsp::LSPAny;
    const METHOD: &'static str = "language/eventNotification";
}

fn jdt_model(command: &str) -> Option<lsp::LSPAny> {
    let root = EditorLspTestContext::root_path();
    let sources = root.join("dir");
    let tests = root.join("spec");
    let generated = root.join("apt");
    Some(match command {
        "java.project.getAll" => {
            let uri = lsp::Uri::from_file_path(root).expect("root");
            vec![uri.as_str()].into()
        }
        "java.project.listSourcePaths" => {
            format!(r#"{{"status":true,"data":[{{"projectName":"orders","path":{sources:?}}}]}}"#)
                .parse()
                .expect("source paths")
        }
        "java.project.getSettings" => format!(
            r#"{{
                "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                "org.eclipse.jdt.ls.core.classpathEntries":[
                    {{"kind":3,"path":{sources:?}}},
                    {{"kind":3,"path":{tests:?},"attributes":{{"test":"true"}}}},
                    {{"kind":3,"path":{generated:?},"attributes":{{"generated":"true"}}}}
                ]
            }}"#
        )
        .parse()
        .expect("Java project settings"),
        _ => return None,
    })
}

fn settle(cx: &mut EditorLspTestContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
}

fn classpath_changed(cx: &EditorLspTestContext) {
    let root_uri = lsp::Uri::from_file_path(EditorLspTestContext::root_path()).expect("root");
    cx.notify::<ProjectEvent>(lsp::LSPAny::from_iter([
        ("eventType", lsp::LSPAny::from(100)),
        ("data", root_uri.as_str().into()),
    ]));
}

async fn setup(cx: &mut TestAppContext) -> EditorLspTestContext {
    cx.update(crate::init);
    let mut cx = EditorLspTestContext::new_with_adapter(
        Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        ),
        FakeLspAdapter {
            name: "jdtls",
            initializer: Some(Box::new(|server| {
                server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move { Ok(jdt_model(&params.command)) },
                );
            })),
            ..Default::default()
        },
        cx,
    )
    .await;
    let workspace = cx.workspace.clone();
    cx.update(|_, cx| {
        trusted_worktrees::init(Default::default(), cx);
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        let project = workspace.read(cx).project().read(cx);
        let tree = project
            .worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        let store = project.worktree_store();
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
    });
    cx.set_state("😀 Aˇbc");
    settle(&mut cx);
    cx
}

#[gpui::test]
async fn java_usages_invalidate_on_pom_change_and_resume_from_jdt(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let uri = cx.buffer_lsp_url.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let hit = hit(&uri, 3);
                async move { Ok(Some(vec![hit])) }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    let (project, tree, fs) = cx.update(|_, cx| {
        let panel = panel.read(cx);
        let project = panel.project.read(cx);
        let tree = panel.query.as_ref().expect("symbol").symbol.worktree_id();
        assert_eq!(
            project.java_project(tree).expect("JDT").status(),
            &JavaImportStatus::Ready
        );
        assert_eq!(panel.tree.count(None), 1);
        (panel.project.clone(), tree, project.fs().as_fake())
    });
    let root = EditorLspTestContext::root_path();
    cx.simulate_keystrokes("space");
    settle(&mut cx);
    cx.update(|_, cx| assert!(matches!(panel.read(cx).preview, Preview::Ready(_))));
    fs.insert_file(root.join("pom.xml"), b"<project/>".to_vec())
        .await;
    settle(&mut cx);
    cx.update(|_, cx| {
        assert_eq!(
            project.read(cx).java_project(tree).expect("JDT").status(),
            &JavaImportStatus::AwaitingBuildSync
        );
        assert!(
            panel.read(cx).tree.rows.is_empty(),
            "stale results survived a POM edit"
        );
        let panel = panel.read(cx);
        assert_eq!(
            panel.state,
            State::Blocked(JavaSemanticState::AwaitingBuildSync)
        );
        assert!(matches!(panel.preview, Preview::Empty));
        assert!(panel.navigation.is_none());
        assert!(panel.snippets.is_empty());
        assert!(panel.snippet_task.is_none());
    });
    cx.simulate_keystrokes("enter f5");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    classpath_changed(&cx);
    settle(&mut cx);
    cx.update(|_, cx| {
        assert_eq!(
            project.read(cx).java_project(tree).expect("JDT").status(),
            &JavaImportStatus::Ready
        );
        assert_eq!(panel.read(cx).tree.count(None), 1);
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cx.update(|_, cx| {
        let store = project.read(cx).worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
    });
    settle(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(panel.query.is_none());
        assert!(panel.tree.rows.is_empty());
        assert!(panel.snippets.is_empty());
        assert!(panel.snippet_task.is_none());
        assert!(matches!(panel.preview, Preview::Empty));
        assert!(panel.navigation.is_none());
        assert!(panel.task.is_none());
    });
}

#[gpui::test]
async fn java_usages_drop_inflight_results_and_do_not_query_a_hidden_panel(
    cx: &mut TestAppContext,
) {
    let mut cx = setup(cx).await;
    let uri = cx.buffer_lsp_url.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, cx| {
                let number = calls.fetch_add(1, Ordering::SeqCst);
                let start = lsp::Position::new(0, if number == 0 { 3 } else { 4 });
                let hit = lsp::Location::new(uri.clone(), lsp::Range::new(start, start));
                async move {
                    if number == 0 {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                    }
                    Ok(Some(vec![hit]))
                }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.update(|_, cx| assert!(panel.read(cx).state == State::Loading));
    classpath_changed(&cx);
    settle(&mut cx);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let hit = panel.read(cx).tree.current().expect("current answer");
        assert_eq!(hit.range.start.character, 4);
    });
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| assert!(!panel.read(cx).active));
    classpath_changed(&cx);
    settle(&mut cx);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cx.dispatch_action(ToggleUsages);
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

fn usage_panel(cx: &mut EditorLspTestContext) -> Entity<JavaUsagesPanel> {
    let workspace = cx.workspace.clone();
    cx.update(|_, cx| {
        workspace
            .read(cx)
            .panel::<JavaUsagesPanel>(cx)
            .expect("Java usages")
    })
}

#[gpui::test]
async fn java_usages_deduplicate_and_refresh_after_edits(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |params, _| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                assert!(!params.context.include_declaration);
                assert_eq!(params.text_document_position.text_document.uri, uri);
                assert_eq!(params.text_document_position.position.character, 4);
                assert_eq!(
                    params.text_document_position.position.line,
                    if call == 0 { 0 } else { 2 }
                );
                let class = hit(&CLASS_URI.parse().expect("class URI"), 3);
                let other = hit(&"https://example.org/Other.java".parse().expect("URL"), 3);
                let hit = hit(&uri, 3);
                async move {
                    Ok(match call {
                        0 => Some(vec![hit.clone(), hit, class, other]),
                        1 => None,
                        _ => Some(vec![hit]),
                    })
                }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(panel.active && panel.state == State::Ready);
        assert_eq!(panel.tree.items.project.len(), 1);
        assert_eq!(panel.tree.items.libraries.len(), 1);
        assert_eq!(panel.tree.items.omitted, 1);
        assert!(panel.tree.items.is_partial());
    });
    let editor = cx.editor.clone();
    let buffer = cx.update(|_, cx| {
        editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("file")
    });
    for _ in 0..2 {
        cx.update(|_, cx| buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "\n")], None, cx)));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(100));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.executor().advance_clock(Duration::from_millis(230));
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cx.update(|_, cx| assert!(panel.read(cx).state == State::Loading));
    cx.executor().advance_clock(Duration::from_millis(190));
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tree.count(None), 1));
    cx.update(|_, cx| {
        buffer.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit([(end - 1..end, "x")], None, cx);
        })
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(panel.read(cx).state == State::Failed);
        assert!(panel.read(cx).tree.rows.is_empty());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cx.update(|_, cx| {
        let symbol = &panel.read(cx).query.as_ref().expect("symbol").symbol;
        let tree = symbol.worktree_id();
        let store = panel.read(cx).project.read(cx).worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(panel.read(cx).query.is_none());
        assert!(panel.read(cx).tree.rows.is_empty());
    });
}

#[gpui::test]
async fn java_code_lens_uses_bound_anchor_and_rejects_cross_server_commands(
    cx: &mut TestAppContext,
) {
    let mut cx = setup(cx).await;
    let editor = cx.editor.clone();
    let (anchor, server_id) = cx.update(|_, cx| {
        let editor = editor.read(cx);
        let buffer = editor.buffer().read(cx).as_singleton().expect("file");
        let anchor = buffer.read(cx).anchor_after("😀 ".len());
        let project = editor
            .workspace()
            .expect("workspace")
            .read(cx)
            .project()
            .clone();
        let server = project
            .read(cx)
            .lsp_store()
            .read(cx)
            .relevant_server_ids_for_capability_check(&buffer, cx)
            .into_iter()
            .next()
            .expect("JDT LS");
        (anchor, server)
    });
    let calls = Arc::new(AtomicUsize::new(0));
    cx.lsp
        .set_request_handler::<lsp::request::GotoImplementation, _, _>({
            let calls = calls.clone();
            move |params, _| {
                assert_eq!(params.text_document_position_params.position.character, 3);
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(None) }
            }
        });
    for id in [server_id, lsp::LanguageServerId(9465)] {
        cx.dispatch_action(OpenJavaLens {
            anchor,
            server_id: id,
            kind: JavaUsageKind::Implementations,
        });
        cx.run_until_parked();
        let panel = usage_panel(&mut cx);
        cx.update(|_, cx| assert_eq!(panel.read(cx).query.is_some(), id == server_id));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn hit(uri: &lsp::Uri, character: u32) -> lsp::Location {
    lsp::Location::new(
        uri.clone(),
        lsp::Range::new(
            lsp::Position::new(0, character),
            lsp::Position::new(0, character + 3),
        ),
    )
}

fn click(cx: &mut EditorLspTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).expect("visible control");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
async fn java_usages_scope_filters_do_not_repeat_requests(cx: &mut TestAppContext) {
    use JavaUsageScope::*;
    let mut cx = setup(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    let file_uri = |path: &str| {
        lsp::Uri::from_file_path(EditorLspTestContext::root_path().join(path)).expect("file")
    };
    let locations = vec![
        hit(&uri, 3),
        hit(&file_uri("spec/Order.java"), 3),
        hit(&file_uri("apt/Generated.java"), 3),
        hit(&file_uri("other/OrderTest.java"), 3),
        hit(&CLASS_URI.parse().expect("class"), 3),
    ];
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let locations = locations.clone();
                async move { Ok(Some(locations)) }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.update(|_, cx| {
        let tree = &panel.read(cx).tree;
        assert_eq!(tree.count(None), 4);
        assert_eq!(tree.count(Some(Production)), 2);
        assert_eq!(tree.count(Some(Test)), 1);
        assert_eq!(tree.count(Some(Unknown)), 1);
        assert_eq!(tree.count(Some(Library)), 1);
        assert_eq!(tree.rows.len(), 7);
        let generated = tree.current().expect("generated item");
        assert!(generated.generated);
        assert_eq!(generated.module.as_deref(), Some("orders"));
    });
    click(&mut cx, "java-usage-row-0");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tree.rows.len(), 5));
    cx.simulate_keystrokes("enter");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tree.rows.len(), 7));
    for (key, scope) in [
        ("right", Some(Library)),
        ("left", None),
        ("left", Some(Production)),
        ("left", Some(Test)),
        ("left", Some(Unknown)),
    ] {
        cx.simulate_keystrokes(key);
        cx.update(|_, cx| {
            let tree = &panel.read(cx).tree;
            assert_eq!(tree.scope, scope);
            if let Some(scope) = scope {
                assert_eq!(tree.current().expect("filtered hit").scope, scope);
                assert_eq!(tree.rows.len(), tree.count(Some(scope)));
            }
        });
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[gpui::test]
async fn java_usages_preserve_location_across_reordering_and_kind_changes(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1300.), px(750.)));
    cx.set_state("😀 Aˇbc Abc Abc");
    cx.run_until_parked();
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            let uri = uri.clone();
            move |params, _| {
                assert_eq!(params.text_document_position.position.character, 4);
                let number = calls.fetch_add(1, Ordering::SeqCst);
                let mut results = vec![hit(&uri, 7), hit(&uri, 11)];
                if number == 0 {
                    results.push(hit(&uri, 3));
                }
                async move { Ok(Some(results)) }
            }
        });
    cx.lsp
        .set_request_handler::<lsp::request::GotoImplementation, _, _>(move |params, _| {
            assert_eq!(params.text_document_position_params.position.character, 4);
            let implementation = hit(&uri, 11);
            async move {
                Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                    implementation,
                ])))
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.simulate_keystrokes("down");
    let selection = |cx: &mut EditorLspTestContext| {
        cx.update(|_, cx| {
            panel
                .read(cx)
                .tree
                .current()
                .expect("selected item")
                .range
                .start
                .character
        })
    };
    assert_eq!(selection(&mut cx), 7);
    cx.simulate_keystrokes("right left");
    assert_eq!(selection(&mut cx), 7);
    classpath_changed(&cx);
    settle(&mut cx);
    assert_eq!(selection(&mut cx), 7);
    click(&mut cx, "java-implementations");
    assert_eq!(selection(&mut cx), 11);
    cx.simulate_keystrokes("r");
    assert_eq!(selection(&mut cx), 7);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cx.simulate_keystrokes("space");
    settle(&mut cx);
    cx.update(|_, cx| assert!(matches!(panel.read(cx).preview, Preview::Ready(_))));
    let results = cx.debug_bounds("java-usages-tree").expect("results");
    let preview = cx.debug_bounds("java-usages-preview").expect("preview");
    assert!(results.right() <= preview.left());
    cx.simulate_resize(gpui::size(px(385.), px(600.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("java-usages-preview").is_some());
    assert!(cx.debug_bounds("java-usages-tree").is_none());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("java-usages-tree").is_some());
    assert!(cx.debug_bounds("java-usages-preview").is_none());
    cx.simulate_keystrokes("enter");
    let start = "😀 Abc ".len();
    cx.assert_editor_selections(vec![start..start + 3]);
}

#[gpui::test]
async fn java_usages_cancel_and_retry_a_slow_query(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, cx| {
                let number = calls.fetch_add(1, Ordering::SeqCst);
                let hit = hit(&uri, 3);
                async move {
                    if number == 0 {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                    }
                    Ok(Some(vec![hit]))
                }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.simulate_keystrokes("escape");
    classpath_changed(&cx);
    settle(&mut cx);
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(panel.active);
        assert_eq!(panel.state, State::Cancelled);
        assert!(panel.tree.rows.is_empty());
        assert!(panel.task.is_none());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.simulate_keystrokes("f5");
    cx.update(|_, cx| assert_eq!(panel.read(cx).state, State::Ready));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[gpui::test]
async fn java_usages_failed_import_requires_a_current_model_before_retry(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let hit = hit(&uri, 3);
                async move { Ok(Some(vec![hit])) }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.lsp
        .set_request_handler::<lsp::request::ExecuteCommand, _, _>(|_, _| async { Ok(None) });
    classpath_changed(&cx);
    settle(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.state, State::Blocked(JavaSemanticState::Failed));
        assert!(panel.tree.rows.is_empty());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.lsp
        .set_request_handler::<lsp::request::ExecuteCommand, _, _>(|params, _| async move {
            Ok(jdt_model(&params.command))
        });
    cx.simulate_keystrokes("f5");
    cx.update(|_, cx| {
        assert_eq!(
            panel.read(cx).state,
            State::Blocked(JavaSemanticState::Loading)
        )
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    settle(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).state, State::Ready));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[gpui::test]
async fn java_usages_load_only_visible_code_and_evict_stale_snippets(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1024.), px(600.)));
    let document = format!("😀 Aˇbc(){}", "\n    Abc();".repeat(79));
    cx.set_state(&document);
    cx.run_until_parked();
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let mut locations = vec![hit(&uri, 3)];
            for line in 1..80 {
                locations.push(lsp::Location::new(
                    uri.clone(),
                    lsp::Range::new(lsp::Position::new(line, 4), lsp::Position::new(line, 7)),
                ));
            }
            async move { Ok(Some(locations)) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    assert!(cx.debug_bounds("java-usage-code-1").is_some());
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tree.items.project.len(), 80);
        assert!(panel.snippets.len() < 32);
        let (line, highlight) = panel
            .snippets
            .get(&0)
            .and_then(Option::as_ref)
            .expect("first line");
        assert_eq!(line, "😀 Abc()");
        assert_eq!(line.get(highlight.clone()), Some("Abc"));
        assert!(!panel.snippets.contains_key(&79));
    });
    cx.simulate_keystrokes("end");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        let (line, highlight) = panel
            .snippets
            .get(&79)
            .and_then(Option::as_ref)
            .expect("last line");
        assert_eq!(line.get(highlight.clone()), Some("Abc"));
        assert!(!panel.snippets.contains_key(&40));
    });
    cx.simulate_keystrokes("right");
    assert!(cx.debug_bounds("java-usage-code-1").is_none());
    cx.simulate_keystrokes("left escape");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(!panel.active);
        assert!(panel.snippets.is_empty());
        assert!(panel.snippet_task.is_none());
    });
}

#[gpui::test]
async fn java_usages_context_menu_previews_the_clicked_occurrence(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1100.), px(720.)));
    cx.set_state("😀 Aˇbc Abc");
    cx.run_until_parked();
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let locations = vec![hit(&uri, 3), hit(&uri, 7)];
            async move { Ok(Some(locations)) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    let hit = cx
        .debug_bounds("java-usage-row-2")
        .expect("second usage")
        .center();
    cx.simulate_mouse_down(hit, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.simulate_mouse_up(hit, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    click(&mut cx, "MENU_ICON-PanelRightOpen");
    settle(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(
            panel.tree.current().expect("preview").range.start.character,
            7
        );
        assert!(matches!(panel.preview, Preview::Ready(_)));
    });
    let cursor = "😀 A".len();
    cx.assert_editor_selections(vec![cursor..cursor]);
    click(&mut cx, "ICON-ArrowUpRight");
    let start = "😀 Abc ".len();
    cx.assert_editor_selections(vec![start..start + 3]);
}

async fn preview_nested_hit(cx: &mut EditorLspTestContext) -> Entity<JavaUsagesPanel> {
    let nested = EditorLspTestContext::root_path().join("orders");
    let workspace = cx.workspace.clone();
    let fs = cx.update(|_, cx| workspace.read(cx).project().read(cx).fs().as_fake());
    fs.insert_tree(
        &nested,
        r#"{"Order.java":"Abc();"}"#.parse::<lsp::LSPAny>().expect("file"),
    )
    .await;
    settle(cx);
    let uri = lsp::Uri::from_file_path(nested.join("Order.java")).expect("order file");
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let location = hit(&uri, 0);
            async move { Ok(Some(vec![location])) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(cx);
    cx.simulate_keystrokes("space");
    settle(cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tree.count(None), 1);
        assert!(panel.snippets.get(&0).is_some_and(Option::is_some));
        assert!(matches!(panel.preview, Preview::Ready(_)));
    });
    panel
}

fn assert_redacted(panel: &Entity<JavaUsagesPanel>, cx: &mut EditorLspTestContext) {
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(
            panel.snippets.is_empty(),
            "a hidden source snippet was retained"
        );
        assert!(matches!(panel.preview, Preview::Empty));
        assert!(panel.navigation.is_none());
        assert!(panel.snippet_task.is_none());
        assert!(panel.tree.rows.is_empty());
    });
}

#[gpui::test]
async fn java_usages_clear_on_nested_privacy_changes(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let panel = preview_nested_hit(&mut cx).await;
    let tree = cx.update(|_, cx| {
        panel
            .read(cx)
            .query
            .as_ref()
            .expect("query")
            .symbol
            .worktree_id()
    });
    let configure = |cx: &mut EditorLspTestContext, settings| {
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(
                            util::rel_path::RelPath::from_unix_str("orders")
                                .expect("orders")
                                .into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        settings,
                        cx,
                    )
                    .expect("valid settings");
            });
        });
    };
    let before = cx.update(|_, cx| panel.read(cx).revision);
    configure(&mut cx, Some(r#"{"tab_size": 2}"#));
    settle(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).revision, before));
    configure(&mut cx, Some(r#"{"private_files":["**/Order.java"]}"#));
    assert_redacted(&panel, &mut cx);
    settle(&mut cx);
    assert_redacted(&panel, &mut cx);
    configure(&mut cx, None);
    settle(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tree.count(None), 1));
}

#[gpui::test]
async fn java_usages_clear_on_nested_worktree_added_and_refresh_on_removal(
    cx: &mut TestAppContext,
) {
    let mut cx = setup(cx).await;
    let panel = preview_nested_hit(&mut cx).await;
    let project = cx.update(|_, cx| panel.read(cx).project.clone());
    let worktree = cx
        .update(|_, cx| {
            project.update(cx, |project, cx| {
                project.create_worktree(EditorLspTestContext::root_path().join("orders"), true, cx)
            })
        })
        .await
        .expect("nested worktree");
    assert_redacted(&panel, &mut cx);
    settle(&mut cx);
    assert_redacted(&panel, &mut cx);
    cx.update(|_, cx| {
        project.update(cx, |project, cx| {
            project.remove_worktree(worktree.read(cx).id(), cx)
        });
    });
    settle(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tree.count(None), 1));
}

#[gpui::test]
async fn java_usage_snippet_keeps_a_whole_short_class_declaration(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1320.), px(760.)));
    cx.set_state("public class Pet extends NaˇmedEntity {");
    cx.run_until_parked();
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let location = lsp::Location::new(
                uri.clone(),
                lsp::Range::new(lsp::Position::new(0, 25), lsp::Position::new(0, 36)),
            );
            async move { Ok(Some(vec![location])) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    cx.simulate_keystrokes("space");
    settle(&mut cx);
    let panel = usage_panel(&mut cx);
    cx.update(|window, cx| {
        let panel = panel.read(cx);
        let row = *panel
            .tree
            .rows
            .get(panel.tree.cursor)
            .expect("selected row");
        let (line, highlight) = panel.snippet_text(row, window).expect("snippet");
        assert_eq!(line, "public class Pet extends NamedEntity {");
        assert_eq!(line.get(highlight), Some("NamedEntity"));
    });
}

#[test]
fn java_usage_snippet_preserves_words_and_utf8_ranges() {
    let prefix = "调用者示例.价格.服务.";
    let snippet = (
        format!("{prefix}charge(order)"),
        prefix.len()..prefix.len() + 6,
    );
    let (text, highlight) = render::fit_snippet(&snippet, 15).expect("trimmed");
    assert_eq!(text, "…服务.charge(order)");
    assert_eq!(text.get(highlight), Some("charge"));
    assert_eq!(render::fit_snippet(&snippet, 80), Some(snippet));
}
