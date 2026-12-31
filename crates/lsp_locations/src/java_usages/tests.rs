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
use workspace::Item as _;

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
        let tree = panel
            .tab
            .query
            .as_ref()
            .expect("symbol")
            .symbol
            .worktree_id();
        assert_eq!(
            project.java_project(tree).expect("JDT").status(),
            &JavaImportStatus::Ready
        );
        assert_eq!(panel.tab.tree.count(None), 1);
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
            panel.read(cx).tab.tree.rows.is_empty(),
            "stale results survived a POM edit"
        );
        let panel = panel.read(cx);
        assert_eq!(
            panel.tab.state,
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
        assert_eq!(panel.read(cx).tab.tree.count(None), 1);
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
        assert!(panel.tab.query.is_none());
        assert!(panel.tab.tree.rows.is_empty());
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
    cx.update(|_, cx| assert!(panel.read(cx).tab.state == State::Loading));
    classpath_changed(&cx);
    settle(&mut cx);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let hit = panel.read(cx).tab.tree.current().expect("current answer");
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
        assert!(panel.active && panel.tab.state == State::Ready);
        assert_eq!(panel.tab.tree.items.project.len(), 1);
        assert_eq!(panel.tab.tree.items.libraries.len(), 1);
        assert_eq!(panel.tab.tree.items.omitted, 1);
        assert!(panel.tab.tree.items.is_partial());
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
    cx.update(|_, cx| assert!(panel.read(cx).tab.state == State::Loading));
    cx.executor().advance_clock(Duration::from_millis(190));
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.tree.count(None), 1));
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
        assert!(panel.read(cx).tab.state == State::Failed);
        assert!(panel.read(cx).tab.tree.rows.is_empty());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cx.update(|_, cx| {
        let symbol = &panel.read(cx).tab.query.as_ref().expect("symbol").symbol;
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
        assert!(panel.read(cx).tab.query.is_none());
        assert!(panel.read(cx).tab.tree.rows.is_empty());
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
        cx.update(|_, cx| assert_eq!(panel.read(cx).tab.query.is_some(), id == server_id));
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
async fn java_usages_back_returns_to_the_exact_same_line_origin(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.set_state("😀 Aˇbc Abc Abc");
    cx.run_until_parked();
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let locations = vec![hit(&uri, 7), hit(&uri, 11)];
            async move { Ok(Some(locations)) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    cx.simulate_keystrokes("down space");
    settle(&mut cx);
    let origin = "😀 A".len();
    cx.assert_editor_selections(vec![origin..origin]);
    cx.simulate_keystrokes("enter");
    let destination = "😀 Abc Abc ".len();
    cx.assert_editor_selections(vec![destination..destination + 3]);
    cx.dispatch_action(workspace::GoBack);
    cx.run_until_parked();
    cx.assert_editor_selections(vec![origin..origin]);
}

#[gpui::test]
async fn java_usages_pinned_queries_keep_distinct_anchors_scopes_and_previews(
    cx: &mut TestAppContext,
) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1240.), px(770.)));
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
                calls.fetch_add(1, Ordering::SeqCst);
                let hits = vec![
                    hit(&uri, 3),
                    hit(&uri, 7),
                    hit(&CLASS_URI.parse().expect("class"), 3),
                ];
                async move { Ok(Some(hits)) }
            }
        });
    cx.lsp
        .set_request_handler::<lsp::request::GotoImplementation, _, _>({
            let calls = calls.clone();
            move |params, _| {
                assert_eq!(params.text_document_position_params.position.character, 8);
                calls.fetch_add(1, Ordering::SeqCst);
                let implementation = hit(&uri, 11);
                async move {
                    Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                        implementation,
                    ])))
                }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.simulate_keystrokes("left down space");
    settle(&mut cx);
    let editor = cx.editor.clone();
    let (first, second, server_id) = cx.update(|_, cx| {
        let source = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("file");
        let panel = panel.read(cx);
        let query = panel.tab.query.as_ref().expect("first query");
        assert!(matches!(panel.preview, Preview::Ready(_)));
        assert_eq!(
            panel
                .tab
                .tree
                .current()
                .expect("second reference")
                .range
                .start
                .character,
            7
        );
        (
            query.anchor,
            source.read(cx).anchor_after("😀 Abc A".len()),
            query.symbol.server_id(),
        )
    });
    click(&mut cx, "java-usage-pin");
    cx.dispatch_action(OpenJavaLens {
        anchor: second,
        server_id,
        kind: JavaUsageKind::Implementations,
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(
            panel.tab.query.as_ref().expect("second query").anchor,
            second
        );
        assert_eq!(panel.tab.kind, JavaUsageKind::Implementations);
        assert_eq!(
            panel
                .tab
                .tree
                .current()
                .expect("implementation")
                .range
                .start
                .character,
            11
        );
        assert_eq!(panel.tab.tree.scope, None);
        assert!(!panel.tab.preview_enabled);
        assert!(matches!(panel.preview, Preview::Empty));
    });
    click(&mut cx, "java-usage-pin");
    click(&mut cx, "java-usage-tab-1");
    settle(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.query.as_ref().expect("first query").anchor, first);
        assert_eq!(panel.tab.kind, JavaUsageKind::References);
        assert_eq!(panel.tab.tree.scope, Some(JavaUsageScope::Production));
        assert_eq!(panel.tab.tree.count(Some(JavaUsageScope::Library)), 1);
        assert_eq!(
            panel
                .tab
                .tree
                .current()
                .expect("second reference")
                .range
                .start
                .character,
            7
        );
        assert!(matches!(panel.preview, Preview::Ready(_)));
    });
    cx.simulate_resize(gpui::size(px(385.), px(600.)));
    cx.run_until_parked();
    click(&mut cx, "java-usage-tab-2");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(
            panel.tab.query.as_ref().expect("second query").anchor,
            second
        );
        assert!(matches!(panel.preview, Preview::Empty));
        assert!(!panel.tab.preview_enabled);
    });
    click(&mut cx, "java-usage-close-tab");
    settle(&mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.query.as_ref().expect("first query").anchor, first);
        assert!(matches!(panel.preview, Preview::Ready(_)));
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[gpui::test]
async fn java_usages_ignore_an_initial_reply_after_the_source_cursor_moves(
    cx: &mut TestAppContext,
) {
    let mut cx = setup(cx).await;
    cx.set_state("😀 Aˇbc Abc");
    cx.run_until_parked();
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, cx| {
            let location = hit(&uri, 7);
            async move {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                Ok(Some(vec![location]))
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Loading));
    cx.set_selections_state("😀 Abc Aˇbc");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Expired));
    assert_redacted(&panel, &mut cx);
}

#[derive(Default)]
struct ClassRequests {
    definitions: AtomicUsize,
    attachments: AtomicUsize,
    contents: AtomicUsize,
}

fn serve_class_source(cx: &mut EditorLspTestContext, delay: Duration) -> Arc<ClassRequests> {
    struct ClassFile;
    impl lsp::request::Request for ClassFile {
        type Params = lsp::TextDocumentIdentifier;
        type Result = Option<String>;
        const METHOD: &'static str = "java/classFileContents";
    }
    let requests = Arc::new(ClassRequests::default());
    cx.lsp.set_request_handler::<lsp::request::ExecuteCommand, _, _>({
        let requests = requests.clone();
        move |params, _| {
            let result = if params.command == "java.project.resolveSourceAttachment" {
                requests.attachments.fetch_add(1, Ordering::SeqCst);
                let root = EditorLspTestContext::root_path();
                let archive = root.join("classes.jar");
                let sources = root.join("sources.jar");
                Some(format!(r#"{{"attributes":{{"jarPath":{archive:?},"sourceAttachmentPath":{sources:?}}}}}"#).parse().expect("source attachment"))
            } else {
                jdt_model(&params.command)
            };
            async move { Ok(result) }
        }
    });
    cx.lsp.set_request_handler::<ClassFile, _, _>({
        let requests = requests.clone();
        move |params, cx| {
            assert_eq!(params.uri.as_str(), CLASS_URI);
            requests.contents.fetch_add(1, Ordering::SeqCst);
            async move {
                if !delay.is_zero() {
                    cx.background_executor().timer(delay).await;
                }
                Ok(Some("😀 Abc".to_owned()))
            }
        }
    });
    requests
}

async fn class_definition(
    cx: &mut TestAppContext,
    attached: bool,
    delay: Duration,
) -> (EditorLspTestContext, Arc<ClassRequests>) {
    let mut cx = setup(cx).await;
    cx.update_global::<SettingsStore, _>(|settings, cx| {
        settings.update_user_settings(cx, |settings| {
            settings.editor.lsp_results_location = Some(editor::OpenResultsIn::Picker);
            settings.editor.go_to_definition_fallback =
                Some(settings::GoToDefinitionFallback::None);
        });
    });
    let root = EditorLspTestContext::root_path();
    let fs = cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().as_fake());
    fs.insert_file(&root.join("classes.jar"), Vec::new()).await;
    if attached {
        fs.insert_file(&root.join("sources.jar"), Vec::new()).await;
    }
    cx.set_state("class Use { Aˇbc value; }");
    settle(&mut cx);
    let requests = serve_class_source(&mut cx, delay);
    cx.set_request_handler::<lsp::request::GotoDefinition, _, _>({
        let requests = requests.clone();
        move |uri, params, _| {
            let position = params.text_document_position_params;
            assert_eq!(position.text_document.uri, uri);
            assert_eq!(position.position, lsp::Position::new(0, 13));
            requests.definitions.fetch_add(1, Ordering::SeqCst);
            let location = hit(&CLASS_URI.parse().expect("class URI"), 3);
            async move { Ok(Some(lsp::GotoDefinitionResponse::Array(vec![location]))) }
        }
    });
    (cx, requests)
}

fn click_class_definition(cx: &mut EditorLspTestContext) {
    let point = cx
        .editor(|editor, _, cx| editor.pixel_position_of_cursor(cx))
        .expect("definition click");
    let modifiers = cx.read(gpui::Modifiers::secondary_key);
    cx.simulate_click(point, modifiers);
    cx.simulate_modifiers_change(gpui::Modifiers::none());
    cx.run_until_parked();
}

fn assert_no_class_opened(cx: &mut EditorLspTestContext) {
    let source = cx.editor.clone();
    cx.update_workspace(|workspace, window, cx| {
        assert_eq!(workspace.active_item_as::<Editor>(cx), Some(source));
        assert_eq!(workspace.items(cx).count(), 1);
        assert_eq!(workspace.panes().len(), 1);
        assert!(!workspace.has_active_modal(window, cx));
        assert_eq!(workspace.project().read(cx).opened_buffers(cx).len(), 1);
    });
}

fn assert_only_class_navigation(cx: &mut EditorLspTestContext, requests: &ClassRequests) {
    assert_eq!(requests.definitions.load(Ordering::SeqCst), 1);
    assert_eq!(requests.attachments.load(Ordering::SeqCst), 1);
    assert_eq!(requests.contents.load(Ordering::SeqCst), 1);
    let source = cx.editor.clone();
    let class = cx.update_workspace(|workspace, window, cx| {
        assert!(!workspace.has_active_modal(window, cx));
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor");
        assert_ne!(
            editor, source,
            "a verified JDT class was read but discarded instead of opened"
        );
        let buffer = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("class source");
        let project = workspace.project().read(cx);
        assert!(project.lsp_store().read(cx).is_java_class(&buffer));
        assert!(buffer.read(cx).read_only());
        assert!(buffer.read(cx).file().is_none());
        assert!(
            project
                .buffer_store()
                .read(cx)
                .get(buffer.read(cx).remote_id())
                .is_none()
        );
        assert_eq!(project.opened_buffers(cx).len(), 1);
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selected = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&snapshot);
            assert_eq!(
                selected.start.0..selected.end.0,
                "😀 ".len().."😀 Abc".len()
            );
        });
        buffer
    });

    #[derive(Default)]
    struct FindDeliveries(usize);
    impl gpui::Global for FindDeliveries {}
    let workspace = cx.workspace.clone();
    cx.update(|window, cx| {
        cx.set_global(editor::semantic_results::OpenSemanticResults(
            |_, _, results, _, cx| {
                let locations = results.checked(cx).expect("current results");
                assert_eq!(locations.len(), 1);
                assert!(
                    locations
                        .first()
                        .expect("source hit")
                        .buffer
                        .read(cx)
                        .file()
                        .is_some(),
                    "library text must stay out of Find"
                );
                cx.default_global::<FindDeliveries>().0 += 1;
            },
        ));
        let local = source
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("ordinary source");
        let query = NavigationQuery::capture(workspace.read(cx).project(), &local, cx)
            .expect("source query");
        // Send a local control through the same registered receiver so a missing
        // Find integration cannot satisfy the library rejection assertion.
        for (buffer, range) in [(class, "😀 ".len().."😀 Abc".len()), (local, 12..15)] {
            let location = Location {
                range: buffer.read(cx).anchor_range_inside(range),
                buffer,
            };
            let file_backed = location.buffer.read(cx).file().is_some();
            if !file_backed {
                let ordinary = query.resolve([location.clone()], cx).expect("local query");
                assert!(ordinary.checked(cx).expect("current query").is_empty());
            }
            let results = project::navigation::NavigationReply::from(vec![location.clone()])
                .verify(&query, cx)
                .expect("valid editor result");
            assert_eq!(results.checked(cx), Some(std::slice::from_ref(&location)));
            assert_eq!(results.can_pin(), file_backed);
            editor::semantic_results::pin(&workspace, "Abc".into(), results, window, cx);
        }
    });
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(cx.global::<FindDeliveries>().0, 1));
    cx.dispatch_action(workspace::GoBack);
    cx.run_until_parked();
    cx.update_workspace(|workspace, _, cx| {
        assert_eq!(workspace.active_item_as::<Editor>(cx), Some(source))
    });
}

#[gpui::test]
async fn java_class_picker_keyboard_opens_attached_read_only_source(cx: &mut TestAppContext) {
    let (mut cx, requests) = class_definition(cx, true, Duration::ZERO).await;
    cx.dispatch_action(editor::actions::GoToDefinition::default());
    cx.run_until_parked();
    assert_only_class_navigation(&mut cx, &requests);
}

#[gpui::test]
async fn java_class_picker_cmd_click_opens_attached_read_only_source(cx: &mut TestAppContext) {
    let (mut cx, requests) = class_definition(cx, true, Duration::ZERO).await;
    click_class_definition(&mut cx);
    assert_only_class_navigation(&mut cx, &requests);
}

#[gpui::test]
async fn java_class_picker_missing_attachment_never_reads_class_text(cx: &mut TestAppContext) {
    let (mut cx, requests) = class_definition(cx, false, Duration::ZERO).await;
    click_class_definition(&mut cx);
    assert_eq!(requests.definitions.load(Ordering::SeqCst), 1);
    assert_eq!(requests.attachments.load(Ordering::SeqCst), 1);
    assert_eq!(requests.contents.load(Ordering::SeqCst), 0);
    assert_no_class_opened(&mut cx);
}

#[gpui::test]
async fn java_class_picker_source_edit_discards_a_late_cmd_click(cx: &mut TestAppContext) {
    let (mut cx, requests) = class_definition(cx, true, Duration::from_secs(1)).await;
    click_class_definition(&mut cx);
    assert_eq!(requests.contents.load(Ordering::SeqCst), 1);
    let source = cx.multibuffer(|buffer, _| buffer.as_singleton().expect("source"));
    cx.update(|_, cx| {
        source.update(cx, |source, cx| {
            let end = source.len();
            source.edit([(end..end, " ")], None, cx);
        })
    });
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_no_class_opened(&mut cx);
}

#[gpui::test]
async fn java_class_picker_revocation_discards_a_late_definition_even_after_retrust(
    cx: &mut TestAppContext,
) {
    let (mut cx, requests) = class_definition(cx, true, Duration::from_secs(1)).await;
    cx.dispatch_action(editor::actions::GoToDefinition::default());
    cx.run_until_parked();
    assert_eq!(requests.contents.load(Ordering::SeqCst), 1);
    cx.update_workspace(|workspace, _, cx| {
        let project = workspace.project().read(cx);
        let tree = project
            .worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        let store = project.worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
    });
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_no_class_opened(&mut cx);
}

#[gpui::test]
async fn java_usages_library_requires_an_attachment_and_stays_read_only(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let root = EditorLspTestContext::root_path();
    let workspace = cx.workspace.clone();
    let project = cx.update(|_, cx| workspace.read(cx).project().clone());
    let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
    let sources = root.join("sources.jar");
    fs.insert_file(&root.join("classes.jar"), Vec::new()).await;
    settle(&mut cx);
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let class = hit(&CLASS_URI.parse().expect("library"), 3);
            async move { Ok(Some(vec![class])) }
        });
    let requests = serve_class_source(&mut cx, Duration::ZERO);
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    click(&mut cx, "java-usage-pin");
    cx.simulate_keystrokes("right enter");
    cx.update(|_, cx| {
        assert_eq!(panel.read(cx).tab.state, State::OpenFailed);
        assert_eq!(project.read(cx).opened_buffers(cx).len(), 1);
    });
    assert_eq!(requests.contents.load(Ordering::SeqCst), 0);
    fs.insert_file(&sources, Vec::new()).await;
    settle(&mut cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let editor = workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .expect("library editor");
        let buffer = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("library buffer");
        assert!(buffer.read(cx).read_only());
        assert!(buffer.read(cx).file().is_none());
        assert!(project.read(cx).lsp_store().read(cx).is_java_class(&buffer));
        assert_eq!(project.read(cx).opened_buffers(cx).len(), 1);
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selected = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&snapshot);
            assert_eq!(
                selected.start.0..selected.end.0,
                "😀 ".len().."😀 Abc".len()
            );
        });
    });
    assert_eq!(requests.contents.load(Ordering::SeqCst), 1);
    cx.dispatch_action(workspace::GoBack);
    cx.run_until_parked();
    let original = cx.editor.clone();
    cx.update(|_, cx| {
        assert_eq!(
            workspace.read(cx).active_item_as::<Editor>(cx),
            Some(original)
        )
    });
}

#[gpui::test]
async fn java_usages_split_opens_the_clicked_hit_and_keeps_the_origin(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    cx.simulate_resize(gpui::size(px(1200.), px(750.)));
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
    click(&mut cx, "java-usage-pin");
    let hit = cx
        .debug_bounds("java-usage-row-2")
        .expect("second reference")
        .center();
    cx.simulate_mouse_down(hit, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.simulate_mouse_up(hit, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    click(&mut cx, "MENU_ICON-Split");
    let workspace = cx.workspace.clone();
    let original = cx.editor.clone();
    cx.update(|_, cx| {
        let workspace = workspace.read(cx);
        assert_eq!(workspace.panes().len(), 2);
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("split editor");
        assert_ne!(editor, original);
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selected = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&snapshot);
            assert_eq!(
                selected.start.0..selected.end.0,
                "😀 Abc ".len().."😀 Abc Abc".len()
            );
        });
    });
    let origin = "😀 A".len();
    cx.assert_editor_selections(vec![origin..origin]);
    cx.dispatch_action(workspace::GoBack);
    cx.run_until_parked();
    cx.update(|_, cx| {
        let editor = workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .expect("returned editor");
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selected = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&snapshot);
            assert_eq!(selected.head().0, origin);
        });
    });
}

#[gpui::test]
async fn java_usages_pins_are_lazy_and_cannot_evict_other_pins(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let workspace = cx.workspace.clone();
    let project = cx.update(|_, cx| workspace.read(cx).project().clone());
    let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
    let root = EditorLspTestContext::root_path();
    let mut hits = vec![hit(&CLASS_URI.parse().expect("library"), 3)];
    for index in 0..35 {
        let path = root.join(format!("dir/Other{index}.java"));
        fs.insert_file(&path, b"Abc();".to_vec()).await;
        hits.push(hit(&lsp::Uri::from_file_path(path).expect("source"), 0));
    }
    settle(&mut cx);
    let calls = Arc::new(AtomicUsize::new(0));
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let hits = hits.clone();
                async move { Ok(Some(hits)) }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    let (anchor, server_id) = cx.update(|_, cx| {
        let query = panel.read(cx).tab.query.as_ref().expect("query");
        (query.anchor, query.symbol.server_id())
    });
    for _ in 0..MAX_TABS {
        click(&mut cx, "java-usage-pin");
        cx.dispatch_action(OpenJavaLens {
            anchor,
            server_id,
            kind: JavaUsageKind::References,
        });
        cx.run_until_parked();
    }
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.other_tabs.len(), MAX_TABS - 1);
        assert_eq!(panel.tab.id, MAX_TABS);
        for tab in panel.other_tabs.iter().chain([&panel.tab]) {
            assert!(tab.pinned);
            assert_eq!(tab.tree.count(None), 35);
            assert_eq!(tab.tree.count(Some(JavaUsageScope::Library)), 1);
        }
        assert_eq!(project.read(cx).opened_buffers(cx).len(), 1);
        assert!(panel.snippets.len() < 32);
    });
    assert_eq!(calls.load(Ordering::SeqCst), MAX_TABS);
    click(&mut cx, "java-usage-tab-1");
    cx.simulate_keystrokes("right escape");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(!panel.active);
        assert!(panel.snippets.is_empty());
        assert!(panel.navigation.is_none());
    });
    cx.dispatch_action(ToggleUsages);
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.id, 1);
        assert_eq!(panel.tab.tree.scope, Some(JavaUsageScope::Library));
        assert!(panel.snippets.is_empty());
        assert_eq!(project.read(cx).opened_buffers(cx).len(), 1);
    });
    assert_eq!(calls.load(Ordering::SeqCst), MAX_TABS);
}

#[gpui::test]
async fn java_usages_a_new_query_does_not_strand_a_pinned_refresh(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let calls = calls.clone();
            move |_, cx| {
                let number = calls.fetch_add(1, Ordering::SeqCst);
                let location = hit(&uri, 3);
                async move {
                    if number == 1 {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                    }
                    Ok(Some(vec![location]))
                }
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    click(&mut cx, "java-usage-pin");
    cx.simulate_keystrokes("f5");
    let (anchor, server_id) = cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.state, State::Loading);
        let query = panel.tab.query.as_ref().expect("pinned query");
        (query.anchor, query.symbol.server_id())
    });
    cx.dispatch_action(OpenJavaLens {
        anchor,
        server_id,
        kind: JavaUsageKind::References,
    });
    cx.run_until_parked();
    click(&mut cx, "java-usage-tab-1");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(panel.tab.pinned);
        assert_eq!(panel.tab.state, State::Cancelled);
        assert!(panel.task.is_none());
    });
    cx.simulate_keystrokes("f5");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Ready));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[gpui::test]
async fn java_usages_switching_tabs_cancels_the_outstanding_query(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let uri = cx.buffer_lsp_url.clone();
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>({
            let uri = uri.clone();
            move |_, _| {
                let location = hit(&uri, 3);
                async move { Ok(Some(vec![location])) }
            }
        });
    cx.lsp
        .set_request_handler::<lsp::request::GotoImplementation, _, _>(move |_, cx| {
            let location = hit(&uri, 3);
            async move {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                Ok(Some(lsp::GotoDefinitionResponse::Array(vec![location])))
            }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    click(&mut cx, "java-usage-pin");
    cx.simulate_keystrokes("space i");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Loading));
    click(&mut cx, "java-usage-tab-1");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.kind, JavaUsageKind::References);
        assert_eq!(panel.tab.state, State::Ready);
        assert!(matches!(panel.preview, Preview::Ready(_)));
        assert!(panel.task.is_none());
    });
    click(&mut cx, "java-usage-tab-2");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.state, State::Cancelled);
        assert!(panel.tab.tree.rows.is_empty());
        assert!(matches!(panel.preview, Preview::Empty));
    });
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
        let tree = &panel.read(cx).tab.tree;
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
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.tree.rows.len(), 5));
    cx.simulate_keystrokes("enter");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.tree.rows.len(), 7));
    for (key, scope) in [
        ("right", Some(Library)),
        ("left", None),
        ("left", Some(Production)),
        ("left", Some(Test)),
        ("left", Some(Unknown)),
    ] {
        cx.simulate_keystrokes(key);
        cx.update(|_, cx| {
            let tree = &panel.read(cx).tab.tree;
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
                .tab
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
        assert_eq!(panel.tab.state, State::Cancelled);
        assert!(panel.tab.tree.rows.is_empty());
        assert!(panel.task.is_none());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.simulate_keystrokes("f5");
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Ready));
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
        assert_eq!(panel.tab.state, State::Blocked(JavaSemanticState::Failed));
        assert!(panel.tab.tree.rows.is_empty());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.lsp
        .set_request_handler::<lsp::request::ExecuteCommand, _, _>(|params, _| async move {
            Ok(jdt_model(&params.command))
        });
    cx.simulate_keystrokes("f5");
    cx.update(|_, cx| {
        assert_eq!(
            panel.read(cx).tab.state,
            State::Blocked(JavaSemanticState::Loading)
        )
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    settle(&mut cx);
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.state, State::Ready));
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
        assert_eq!(panel.tab.tree.items.project.len(), 80);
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
            panel
                .tab
                .tree
                .current()
                .expect("preview")
                .range
                .start
                .character,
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
        assert_eq!(panel.tab.tree.count(None), 1);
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
        assert!(panel.tab.tree.rows.is_empty());
    });
}

#[gpui::test]
async fn java_usages_invalidate_pinned_queries_after_a_target_edit(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let panel = preview_nested_hit(&mut cx).await;
    let (anchor, server_id, project) = cx.update(|_, cx| {
        let panel = panel.read(cx);
        let query = panel.tab.query.as_ref().expect("query");
        (
            query.anchor,
            query.symbol.server_id(),
            panel.project.clone(),
        )
    });
    click(&mut cx, "java-usage-pin");
    cx.dispatch_action(OpenJavaLens {
        anchor,
        server_id,
        kind: JavaUsageKind::References,
    });
    cx.run_until_parked();
    click(&mut cx, "java-usage-pin");
    cx.simulate_keystrokes("space");
    settle(&mut cx);
    let fs = cx.update(|_, cx| {
        assert!(matches!(panel.read(cx).preview, Preview::Ready(_)));
        project.read(cx).fs().as_fake()
    });
    let path = EditorLspTestContext::root_path().join("orders/Order.java");
    fs.insert_file(&path, b"Other();".to_vec()).await;
    settle(&mut cx);
    assert_redacted(&panel, &mut cx);
    fs.insert_file(&path, b"Abc();".to_vec()).await;
    settle(&mut cx);
    click(&mut cx, "java-usage-tab-1");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        for tab in panel.other_tabs.iter().chain([&panel.tab]) {
            assert_eq!(tab.state, State::Expired);
            assert!(tab.query.is_none());
            assert!(tab.analysis.is_none());
            assert!(tab.tree.rows.is_empty());
            assert!(tab.tree.items.project.is_empty());
            assert!(!tab.preview_enabled);
        }
    });
    cx.simulate_keystrokes("space enter f5");
    assert_redacted(&panel, &mut cx);
}

#[gpui::test]
async fn java_usages_an_unrelated_worktree_cannot_displace_a_pin(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let workspace = cx.workspace.clone();
    let project = cx.update(|_, cx| workspace.read(cx).project().clone());
    let other_root = EditorLspTestContext::root_path().with_file_name("other");
    let other_file = other_root.join("dir/file.java");
    let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
    fs.insert_tree(
        &other_root,
        r#"{"dir":{"file.java":"😀 Abc"}}"#.parse::<lsp::LSPAny>().expect("second file"),
    )
    .await;
    let other = cx
        .update(|_, cx| {
            project.update(cx, |project, cx| {
                project.create_worktree(&other_root, true, cx)
            })
        })
        .await
        .expect("unrelated worktree");
    settle(&mut cx);
    let uri = cx.buffer_lsp_url.clone();
    let foreign = lsp::Uri::from_file_path(&other_file).expect("foreign path");
    cx.lsp
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let hits = vec![hit(&foreign, 3), hit(&uri, 3)];
            async move { Ok(Some(hits)) }
        });
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    let panel = usage_panel(&mut cx);
    // The shared source policy blocks inspection while any worktree is restricted.
    assert_redacted(&panel, &mut cx);
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| {
        let store = project.read(cx).worktree_store();
        let tree = other.read(cx).id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
    });
    settle(&mut cx);
    cx.dispatch_action(FindUsages);
    cx.run_until_parked();
    click(&mut cx, "java-usage-pin");
    fs.insert_file(&other_file, b"Other();".to_vec()).await;
    settle(&mut cx);
    let original = cx.buffer_lsp_url.clone();
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab.state, State::Ready);
        assert_eq!(panel.tab.tree.items.omitted, 1);
        assert_eq!(panel.tab.tree.count(None), 1);
        assert!(panel.tab.pinned);
        assert_eq!(
            panel.tab.tree.current().expect("original target").uri(),
            &original
        );
        let store = project.read(cx).worktree_store();
        let tree = other.read(cx).id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
    });
    settle(&mut cx);
    assert_redacted(&panel, &mut cx);
    cx.update(|_, cx| assert!(!panel.read(cx).tab.pinned));
}

#[gpui::test]
async fn java_usages_trust_loss_clears_active_and_inactive_pins(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let panel = preview_nested_hit(&mut cx).await;
    let (anchor, server_id, tree) = cx.update(|_, cx| {
        let query = panel.read(cx).tab.query.as_ref().expect("query");
        (
            query.anchor,
            query.symbol.server_id(),
            query.symbol.worktree_id(),
        )
    });
    click(&mut cx, "java-usage-pin");
    cx.dispatch_action(OpenJavaLens {
        anchor,
        server_id,
        kind: JavaUsageKind::References,
    });
    cx.run_until_parked();
    click(&mut cx, "java-usage-pin");
    cx.simulate_keystrokes("space");
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.other_tabs.len(), 1);
        assert!(panel.navigation.is_some());
        let store = panel.project.read(cx).worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
    });
    settle(&mut cx);
    assert_redacted(&panel, &mut cx);
    cx.update(|_, cx| {
        let panel = panel.read(cx);
        assert!(panel.tab.query.is_none());
        assert!(panel.other_tabs.is_empty());
    });
}

#[gpui::test]
async fn java_usages_clear_on_nested_privacy_changes(cx: &mut TestAppContext) {
    let mut cx = setup(cx).await;
    let panel = preview_nested_hit(&mut cx).await;
    let tree = cx.update(|_, cx| {
        panel
            .read(cx)
            .tab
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
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.tree.count(None), 1));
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
    cx.update(|_, cx| assert_eq!(panel.read(cx).tab.tree.count(None), 1));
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
            .tab
            .tree
            .rows
            .get(panel.tab.tree.cursor)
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
