use super::*;
use futures::StreamExt as _;
use gpui::TestAppContext;
use project::lsp_store::OpenLspBufferHandle;
use util::path;

struct Fixture {
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    server: lsp::FakeLanguageServer,
    _registration: OpenLspBufferHandle,
}

impl Fixture {
    async fn new(cx: &mut TestAppContext) -> Self {
        let fs = crate::e2e_tests::init_test(cx).await;
        fs.insert_tree(
            path!("/demo"),
            json!({
                "app.rs":"fn entry() {}",
                "other.rs":"fn another() {}",
                "secret.rs":"fn hidden() {}",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/demo").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    rename_provider: Some(OneOf::Left(true)),
                    definition_provider: Some(OneOf::Left(true)),
                    references_provider: Some(OneOf::Left(true)),
                    signature_help_provider: Some(Default::default()),
                    implementation_provider: Some(lsp::ImplementationProviderCapability::Simple(
                        true,
                    )),
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                        lsp::CodeActionOptions {
                            resolve_provider: Some(true),
                            ..Default::default()
                        },
                    )),
                    document_formatting_provider: None,
                    document_range_formatting_provider: Some(OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let (buffer, registration) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/demo/app.rs"), cx)
            })
            .await
            .expect("open");
        let server = servers.next().await.expect("server");
        cx.run_until_parked();
        Self {
            project,
            buffer,
            server,
            _registration: registration,
        }
    }

    fn query(
        &self,
        action: &str,
        value: Option<&str>,
        cx: &mut TestAppContext,
    ) -> Task<Result<Semantic>> {
        cx.update(|cx| {
            query(
                self.project.clone(),
                self.buffer.clone(),
                3..8,
                action,
                value,
                cx,
            )
        })
    }
}

fn name() -> lsp::Range {
    lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 8))
}

fn uri(path: &str) -> lsp::Uri {
    lsp::Uri::from_file_path(path).expect("file URI")
}

#[gpui::test]
async fn definition_and_references_filter_before_opening(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .server
        .set_request_handler::<request::GotoDefinition, _, _>(|_, _| async { Ok(None) });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|params, _| async move {
            assert_eq!(params.text_document_position.position, name().start);
            Ok(Some(vec![
                lsp::Location::new(uri(path!("/demo/secret.rs")), name()),
                lsp::Location::new(uri(path!("/outside/app.rs")), name()),
                lsp::Location::new(uri(path!("/demo/other.rs")), name()),
            ]))
        });
    let result = fixture
        .query("definition", None, cx)
        .await
        .expect("empty match");
    assert_eq!(result.data["status"], "no_match");
    let result = fixture
        .query("references", None, cx)
        .await
        .expect("references");
    assert_eq!(result.data["status"], "partial");
    assert_eq!(result.locations.len(), 1);
    fixture.project.read_with(cx, |project, cx| {
        assert_eq!(project.opened_buffers(cx).len(), 2);
        assert_eq!(project.worktrees(cx).count(), 1);
    });
}

#[gpui::test]
async fn rename_builds_a_plan_without_altering_the_buffer(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .server
        .set_request_handler::<request::Rename, _, _>(|params, _| async move {
            let uri = params.text_document_position.text_document.uri;
            Ok(Some(lsp::WorkspaceEdit {
                changes: Some(
                    [(uri, vec![lsp::TextEdit::new(name(), params.new_name)])]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            }))
        });
    let plan = fixture
        .query("rename", Some("updated"), cx)
        .await
        .expect("plan");
    assert_eq!(plan.edits.len(), 1);
    let (buffer, version, edits) = plan.edits.first().expect("plan");
    assert_eq!(edits, &[(3..8, "updated".to_owned())]);
    assert_eq!(buffer, &fixture.buffer);
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn entry() {}");
        assert_eq!(&buffer.version(), version);
        assert!(!buffer.is_dirty());
    });
}

fn unsolicited_edit() -> lsp::ApplyWorkspaceEditParams {
    lsp::ApplyWorkspaceEditParams {
        label: None,
        edit: lsp::WorkspaceEdit {
            changes: Some(
                [(
                    uri(path!("/demo/app.rs")),
                    vec![lsp::TextEdit::new(name(), "unapproved".into())],
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        },
    }
}

#[gpui::test]
async fn language_server_cannot_push_an_edit_during_a_query(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let server = Arc::downgrade(&fixture.server.server);
    fixture
        .server
        .set_request_handler::<request::GotoDefinition, _, _>(move |_, _| {
            let server = server.clone();
            async move {
                let response = server
                    .upgrade()
                    .context("server")?
                    .request::<request::ApplyWorkspaceEdit>(
                        unsolicited_edit(),
                        Duration::from_secs(5),
                    )
                    .await
                    .into_response()?;
                ensure!(!response.applied, "unapproved edit applied");
                Ok(None)
            }
        });
    let result = fixture.query("definition", None, cx).await;
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn entry() {}"
    );
    assert_eq!(result.expect("query").data["status"], "no_match");
    let response = fixture
        .server
        .request::<request::ApplyWorkspaceEdit>(unsolicited_edit(), Duration::from_secs(5))
        .await
        .into_response()
        .expect("normal editor edit");
    assert!(response.applied);
}

#[gpui::test]
async fn unsupported_edits_and_ambiguous_ranges_are_rejected_before_planning(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let file = uri(path!("/demo/app.rs"));
    let data = json!({"range": name(), "newText": "changed"});
    let insert = json!({"range": lsp::Range::new(name().start,name().start), "newText":"+"});
    let current = json!({"uri": file, "version": 0});
    let text_edit = json!({"textDocument": current, "edits":[data]});
    for (case, edit) in [
        json!({"documentChanges":[text_edit,{"kind":"delete","uri":file}]}),
        json!({"documentChanges":[text_edit,{"kind":"create","uri":file}]}),
        json!({"documentChanges":[text_edit,{"kind":"rename","oldUri":file,"newUri":file}]}),
        json!({"documentChanges":[text_edit],"changes":{}}),
        json!({"documentChanges":[text_edit, text_edit]}),
        json!({"documentChanges":[{"textDocument":current,"edits":[{"range":name(),"newText":"changed","annotationId":"annotation"}]}]}),
        json!({"documentChanges":[{"textDocument":current,"edits":[{"range":name(),"snippet":{"kind":"snippet","value":"x"}}]}]}),
        json!({"documentChanges":[{"textDocument":{"uri":file,"version":9},"edits":[data]}]}),
        json!({"changes":{(file.as_str()):[data],(uri(path!("/demo/secret.rs")).as_str()):[data]}}),
        json!({"changes":{(file.as_str()):[data],(uri(path!("/outside/app.rs")).as_str()):[data]}}),
        json!({"changes":{(file.as_str()):[data, insert]}}),
        json!({"changes":{(file.as_str()):[data, data]}}),
        json!({"changes":{(file.as_str()):[insert, insert]}}),
        json!({"changes":{(file.as_str()):[{"range":lsp::Range::new(name().end,name().start),"newText":"x"}]}}),
        json!({"changes":{(file.as_str()):[{"range":lsp::Range::new(name().start,lsp::Position::new(0,120)),"newText":"x"}]}}),
        json!({"changes":{(file.as_str()):[{"range":name(),"newText":"token=synthetic"}]}}),
        json!({"changes":{"file:///demo/%2e%2e/demo/app.rs":[data]}}),
    ].into_iter().enumerate() {
        fixture
            .server
            .set_request_handler::<edit::Wire<request::Rename>, _, _>(move |_, _| {
                let edit = edit.clone();
                async move { Ok(edit) }
            });
        assert!(fixture.query("rename", Some("changed"), cx).await.is_err(),"accepted case {case}");
    }
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn entry() {}"
    );
    fixture.project.read_with(cx, |project, cx| {
        assert_eq!(project.opened_buffers(cx).len(), 1)
    });
}

#[gpui::test]
async fn action_fingerprint_and_resolution_both_fail_closed(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let candidates = |serial| {
        json!([
            {"title":"Needs command", "command":"server.command"},
            {"title":"Disabled", "disabled":{"reason":"unsafe"}, "data":{}},
            {"title":"Unsafe", "edit":{"documentChanges":[{"kind":"delete","uri":uri(path!("/demo/app.rs"))}]}},
            {"title":"Fix entry", "data":{"serial":serial}},
        ])
    };
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CodeActionRequest>, _, _>(
            move |_, _| async move { Ok(candidates(1)) },
        );
    let result = fixture
        .query("actions", None, cx)
        .await
        .expect("action list");
    let actions = result.data["actions"].as_array().expect("actions");
    assert_eq!(actions.len(), 1);
    let candidate = actions.first().expect("safe candidate");
    assert_eq!(candidate["title"], "Fix entry");
    let id = candidate["id"].as_str().expect("id");
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CodeActionResolveRequest>, _, _>(|_, _| async {
            Ok(json!({"title":"Fix entry","command":{"title":"Bad", "command":"server.command"}}))
        });
    assert!(fixture.query("apply_action", Some(id), cx).await.is_err());
    fixture.server.set_request_handler::<edit::Wire<request::CodeActionResolveRequest>,_,_>(|_,_|async {
        Ok(json!({"title":"Fix entry","edit": {"changes":{(uri(path!("/demo/app.rs")).as_str()):[{"range":name(),"newText":"fixed"}]}}}))
    });
    let plan = fixture
        .query("apply_action", Some(id), cx)
        .await
        .expect("text action");
    assert_eq!(plan.edits.len(), 1);
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CodeActionRequest>, _, _>(
            move |_, _| async move { Ok(candidates(2)) },
        );
    assert!(
        matches!(fixture.query("apply_action", Some(id),cx).await, Err(error) if error.to_string() == "no_matching_action")
    );
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn entry() {}"
    );
}

#[gpui::test]
async fn formatting_requires_the_selected_range_and_exact_utf16(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .server
        .set_request_handler::<request::RangeFormatting, _, _>(|params, _| async move {
            assert_eq!(params.range, name());
            Ok(Some(vec![lsp::TextEdit::new(
                params.range,
                "entry ".into(),
            )]))
        });
    let result = fixture
        .query("format", None, cx)
        .await
        .expect("range format");
    assert_eq!(result.edits.len(), 1);
    fixture
        .server
        .set_request_handler::<request::RangeFormatting, _, _>(|params, _| async move {
            Ok(Some(vec![lsp::TextEdit::new(
                lsp::Range::new(lsp::Position::new(0, 0), params.range.end),
                "fn entry ".into(),
            )]))
        });
    assert!(fixture.query("format", None, cx).await.is_err());
    fixture
        .buffer
        .update(cx, |buffer, cx| buffer.edit([(0..0, "😀")], None, cx));
    cx.run_until_parked();
    fixture.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.text_snapshot();
        let split = lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1));
        assert!(byte_range(&snapshot, split).is_err());
        let emoji = lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 2));
        assert_eq!(
            byte_range(&snapshot, emoji).expect("whole code point"),
            0..4
        );
        assert_eq!(buffer.text(), "😀fn entry() {}");
    });
}

#[gpui::test]
async fn multi_document_plan_is_bound_to_pre_request_buffer_versions(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let other = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/demo/other.rs"), cx)
        })
        .await
        .expect("second document");
    let edit = json!({"range":name(), "newText":"new_name"});
    let response = json!({"changes":{
        (uri(path!("/demo/app.rs")).as_str()):[edit],
        (uri(path!("/demo/other.rs")).as_str()):[edit],
    }});
    fixture
        .server
        .set_request_handler::<edit::Wire<request::Rename>, _, _>({
            let response = response.clone();
            move |_, _| {
                let response = response.clone();
                async move { Ok(response) }
            }
        });
    let plan = fixture
        .query("rename", Some("new_name"), cx)
        .await
        .expect("batch plan");
    assert_eq!(plan.edits.len(), 2);
    fixture
        .server
        .set_request_handler::<edit::Wire<request::Rename>, _, _>({
            let target = other.clone();
            move |_, mut cx| {
                let response = response.clone();
                let target = target.clone();
                async move {
                    target.update(&mut cx, |buffer, cx| {
                        buffer.edit([(0..0, "// concurrent\n")], None, cx)
                    });
                    Ok(response)
                }
            }
        });
    assert!(
        matches!(fixture.query("rename",Some("new_name"),cx).await, Err(error) if error.to_string() == "stale")
    );
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn entry() {}"
    );
    assert_eq!(
        other.read_with(cx, |buffer, _| buffer.text()),
        "// concurrent\nfn another() {}"
    );
}

#[gpui::test]
async fn dynamic_registration_must_match_the_document(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .server
        .set_request_handler::<request::Formatting, _, _>(|_, _| async {
            Ok(Some(vec![lsp::TextEdit::new(name(), "formatted".into())]))
        });
    for (language, expected) in [("other", false), ("rust", true)] {
        let params = serde_json::from_value(json!({"registrations":[{
            "id":language, "method":"textDocument/formatting",
            "registerOptions":{"documentSelector":[{"pattern":format!("**/*.{}", if expected{"rs"}else{"tsx"})}]}
        }]})).expect("registration");
        fixture
            .server
            .request::<request::RegisterCapability>(params, Duration::from_secs(5))
            .await
            .into_response()
            .expect("register formatting");
        cx.run_until_parked();
        let result = cx
            .update(|cx| {
                query(
                    fixture.project.clone(),
                    fixture.buffer.clone(),
                    3..3,
                    "format",
                    None,
                    cx,
                )
            })
            .await;
        if expected {
            assert_eq!(result.expect("matching registration").edits.len(), 1);
        } else {
            assert!(matches!(result,Err(error) if error.to_string()=="unsupported"));
        }
    }
}

#[gpui::test]
async fn diagnostics_separate_local_quality_and_hide_unsafe_messages(cx: &mut TestAppContext) {
    use language::{
        Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSet, DiagnosticSourceKind,
    };
    let fixture = Fixture::new(cx).await;
    let pending = fixture
        .query("quality", None, cx)
        .await
        .expect("no local report");
    assert_eq!(pending.data["status"], "not_ready");
    assert!(pending.data.get("diagnostics").is_none());
    fixture.buffer.update(cx, |buffer, cx| {
        for (server_id, kind, source, message, code) in [
            (
                fixture.server.server.server_id(),
                DiagnosticSourceKind::Pushed,
                "ts",
                "password=synthetic",
                2322,
            ),
            (
                lsp::LanguageServerId(998),
                DiagnosticSourceKind::Other,
                "Sonar · Luma Code Quality",
                "Unused variable",
                1848,
            ),
        ] {
            let diagnostic = Diagnostic {
                is_primary: true,
                source_kind: kind,
                source: Some(source.into()),
                message: DiagnosticMessage::plain(message),
                code: Some(lsp::NumberOrString::Number(code)),
                data: Some(json!({"command":"do not send server data"})),
                ..Default::default()
            };
            let issues = DiagnosticSet::from_sorted_entries(
                [DiagnosticEntry::new(
                    buffer.anchor_before(3)..buffer.anchor_before(8),
                    diagnostic,
                )],
                &buffer.text_snapshot(),
            );
            buffer.update_diagnostics(server_id, issues, cx);
        }
    });
    let diagnostics = fixture
        .query("diagnostics", None, cx)
        .await
        .expect("published");
    assert_eq!(diagnostics.data["status"], "published");
    assert_eq!(diagnostics.data["diagnostics"][0]["code"], 2322);
    assert!(diagnostics.data["diagnostics"][0]["message"].is_null());
    assert_eq!(diagnostics.locations.len(), 1);
    assert!(!diagnostics.data.to_string().contains("synthetic"));
    let local = fixture
        .query("quality", None, cx)
        .await
        .expect("local report");
    assert_eq!(local.data["diagnostics"][0]["message"], "Unused variable");
    assert_eq!(local.locations.len(), 1);
    assert!(!local.data.to_string().contains("command"));
}

#[gpui::test]
async fn absent_and_failed_servers_are_not_empty_search_results(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|_, _| async {
            bail!("synthetic backend failure")
        });
    assert!(
        matches!(fixture.query("references",None,cx).await,Err(error) if error.to_string()=="failed")
    );
    let document = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/demo/other.rs"), cx)
        })
        .await
        .expect("unregistered document");
    let missing = cx
        .update(|cx| {
            query(
                fixture.project.clone(),
                document,
                3..8,
                "references",
                None,
                cx,
            )
        })
        .await;
    assert!(matches!(missing,Err(error) if error.to_string()=="not_ready"));
}

#[gpui::test]
async fn hierarchy_and_signatures_use_only_the_visible_result(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let item = |path: &str| {
        json!({
            "uri":uri(path), "name":"entry", "kind":12, "selectionRange":name(), "range":name(),
            "data":{"opaque":"not for model"}
        })
    };
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CallHierarchyPrepare>, _, _>(
            move |_, _| async move { Ok(json!([item(path!("/demo/app.rs"))])) },
        );
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CallHierarchyIncomingCalls>, _, _>(
            move |params, _| async move {
                assert_eq!(params.item.data, Some(json!({"opaque":"not for model"})));
                Ok(json!([{"from":item(path!("/demo/other.rs")),"fromRanges":[name()]}]))
            },
        );
    fixture
        .server
        .set_request_handler::<edit::Wire<request::CallHierarchyOutgoingCalls>, _, _>(
            move |_, _| async move {
                Ok(json!([{"to":item(path!("/demo/other.rs")),"fromRanges":[name()]}]))
            },
        );
    fixture.server.set_request_handler::<edit::Wire<request::GotoImplementation>,_,_>(|_,_|async {
        Ok(json!([{"targetUri":uri(path!("/demo/other.rs")),"targetSelectionRange":name(),"targetRange":name()}]))
    });
    fixture.server.set_request_handler::<edit::Wire<request::SignatureHelpRequest>,_,_>(|_,_|async {
        Ok(json!({"signatures":[{"label":"entry(count: Integer)","documentation":"not for model"},{"label":"entry(price: Double)"},{"label":"token=synthetic"}]}))
    });
    for action in ["callers", "callees", "implementations"] {
        let result = fixture.query(action, None, cx).await.expect("navigation");
        assert_eq!(result.data["status"], "ok");
        assert_eq!(result.locations.len(), 1);
        assert_ne!(
            result.locations.first().map(|(target, _)| target),
            Some(&fixture.buffer)
        );
        assert!(!result.data.to_string().contains("opaque"));
    }
    let result = fixture
        .query("signature", None, cx)
        .await
        .expect("signature");
    assert_eq!(
        result.data["signatures"],
        json!(["entry(count: Integer)", "entry(price: Double)"])
    );
    for forbidden in ["not for model", "token"] {
        assert!(!result.data.to_string().contains(forbidden));
    }
}

#[gpui::test]
async fn unsaved_java_context_does_not_imply_an_index_result(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture
        .buffer
        .update(cx, |buffer, cx| buffer.edit([(3..8, "updated")], None, cx));
    let result = fixture
        .query("spring", Some("beans"), cx)
        .await
        .expect("unpublished index");
    assert_eq!(result.data["status"], "not_ready");
    assert_eq!(result.data["reason"], "unsaved_document_not_indexed");
    assert!(
        fixture
            .query("java", Some("/outside/doc.java"), cx)
            .await
            .is_err()
    );
}

#[gpui::test]
async fn cancelling_one_preview_keeps_other_previews_protected(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let (started, ready) = async_channel::bounded(2);
    fixture
        .server
        .set_request_handler::<request::GotoDefinition, _, _>(move |_, _| {
            let started = started.clone();
            async move {
                started.send(()).await?;
                futures::future::pending().await
            }
        });
    let first = fixture.query("definition", None, cx);
    let second = fixture.query("definition", None, cx);
    ready.recv().await.expect("first query");
    ready.recv().await.expect("second query");
    drop(first);
    cx.run_until_parked();
    let response = fixture
        .server
        .request::<request::ApplyWorkspaceEdit>(unsolicited_edit(), Duration::from_secs(5))
        .await
        .into_response()
        .expect("protected");
    assert!(!response.applied);
    drop(second);
    cx.run_until_parked();
    let response = fixture
        .server
        .request::<request::ApplyWorkspaceEdit>(unsolicited_edit(), Duration::from_secs(5))
        .await
        .into_response()
        .expect("editor");
    assert!(response.applied);
}
