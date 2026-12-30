use super::*;
use crate::{
    lsp_store::OpenLspBufferHandle,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use fs::{FakeFs, Fs};
use futures::StreamExt as _;
use gpui::TestAppContext;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use serde_json::json;
use settings::SettingsStore;
use util::path;

struct Fixture {
    fs: Arc<FakeFs>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    server: lsp::FakeLanguageServer,
    _handle: OpenLspBufferHandle,
}

const A: &str = "class A {}\n";
const B: &str = "class Client { A value; String text = \"A\"; }\n";

async fn fixture(cx: &mut TestAppContext) -> Fixture {
    fixture_with_processor(cx, false).await
}

async fn fixture_with_processor(cx: &mut TestAppContext, include_generated_root: bool) -> Fixture {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        trusted_worktrees::init(Default::default(), cx);
    });
    let root = Path::new(path!("/app"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root,json!({"lib":{"A.java":A},"client":{"Client.java":B},"spring":{"beans.xml":"<bean class=\"A\"/>"}})).await;
    if include_generated_root {
        fs.insert_tree(root.join("derived"), json!({"Client.java": B}))
            .await;
    }
    let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
    let (worktrees, tree, mut servers) = project.read_with(cx, |project, cx| {
        project.languages().add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        let servers = project.languages().register_fake_lsp(
            "Java",
            FakeLspAdapter {
                name: "jdtls",
                initializer: Some(Box::new(move |server| {
                    let uri = lsp::Uri::from_file_path(Path::new(path!("/app"))).expect("root");
                    let root = uri.as_str().trim_end_matches('/');
                    let mut data = serde_json::from_str::<Value>(
                        &include_str!("../java_project/jdt_responses.json")
                            .replace("file:/project/", &format!("{root}/"))
                            .replace(
                                "/project/",
                                &format!("{}/", Path::new(path!("/app")).display())
                                    .replace('\\', "/"),
                            ),
                    )
                    .expect("import")["plain"]
                        .take();
                    if include_generated_root {
                        let path = Path::new(path!("/app")).join("derived");
                        data["sourcePaths"]["data"]
                            .as_array_mut()
                            .expect("source paths")
                            .push(json!({"path":path, "projectName":"complete_c28b9dcc"}));
                        data["entries"][format!("{root}/")]["org.eclipse.jdt.ls.core.classpathEntries"]
                            .as_array_mut()
                            .expect("classpath entries")
                            .push(json!({"kind":3, "path":path, "attributes":{"m2e-apt":"true"}}));
                    }
                    server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                        move |params, _| {
                            let value = match params.command.as_str() {
                                "java.project.getAll" if params.arguments.is_empty() => {
                                    data["projects"].clone()
                                }
                                "java.project.getAll" => data["all"].clone(),
                                "java.project.listSourcePaths" => data["sourcePaths"].clone(),
                                "java.project.getSettings" => data["entries"][params
                                    .arguments
                                    .first()
                                    .and_then(Value::as_str)
                                    .expect("project URI")]
                                .clone(),
                                _ => Value::Null,
                            };
                            async move { Ok(Some(value)) }
                        },
                    );
                })),
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                        lsp::TextDocumentSyncKind::INCREMENTAL,
                    )),
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                        prepare_provider: Some(true),
                        work_done_progress_options: Default::default(),
                    })),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        (
            project.worktree_store(),
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id(),
            servers,
        )
    });
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.trust(
                    &worktrees,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                )
            })
    });
    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(root.join("lib/A.java"), cx)
        })
        .await
        .expect("open Java");
    let mut server = servers.next().await.expect("JDT");
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    project.read_with(cx, |project, _| {
        assert_eq!(
            project.java_project(tree).expect("import").status(),
            &crate::java_project::JavaImportStatus::Ready
        )
    });
    Fixture {
        fs,
        project,
        buffer,
        server,
        _handle: handle,
    }
}

fn uri(path: &str) -> String {
    lsp::Uri::from_file_path(Path::new(path!("/app")).join(path))
        .expect("local URI")
        .as_str()
        .to_owned()
}

fn rename() -> Value {
    let text = |path: &str, start: u32| json!({"textDocument":{"uri":uri(path),"version":null},"edits":[{"range":{"start":{"line":0,"character":start},"end":{"line":0,"character":start+1}},"newText":"Renamed"}]});
    json!({"changes":{},"documentChanges":[text("lib/A.java",6),text("client/Client.java",15),text("spring/beans.xml",13),{"kind":"rename","oldUri":uri("lib/A.java"),"newUri":uri("lib/Renamed.java")}]})
}

impl Fixture {
    async fn preview(&self, edit: Value, cx: &mut TestAppContext) -> Result<Arc<JavaPreview>> {
        let request = self.project.update(cx, |project, cx| {
            let start = self.buffer.read(cx).anchor_after(6);
            JavaRequest::new(project, self.buffer.clone(), start..start, None, cx)
        })?;
        let Step::Preview(preview) = cx
            .spawn(async move |mut cx| {
                request
                    .preview("A → Renamed".to_owned(), edit, &mut cx)
                    .await
            })
            .await?
        else {
            anyhow::bail!("Missing preview")
        };
        Ok(preview)
    }

    async fn apply(&self, preview: Arc<JavaPreview>, cx: &mut TestAppContext) -> Result<()> {
        let result = self
            .project
            .update(cx, |project, cx| {
                project.apply_java_refactoring(preview, cx)
            })
            .await;
        cx.run_until_parked();
        result
    }

    async fn assert_original(&self, cx: &mut TestAppContext) {
        assert_eq!(
            self.fs
                .load(Path::new(path!("/app/lib/A.java")))
                .await
                .expect("original file"),
            A
        );
        assert_eq!(
            self.fs
                .load(Path::new(path!("/app/client/Client.java")))
                .await
                .expect("consumer"),
            B
        );
        assert!(
            !self
                .fs
                .is_file(Path::new(path!("/app/lib/Renamed.java")))
                .await
        );
        self.buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), A);
            assert!(!buffer.read_only() && !buffer.is_dirty());
        });
    }
}

#[gpui::test]
async fn java_shortcuts_filter_kind_before_resolving_or_editing(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    fixture.server.set_request_handler::<lsp::request::CodeActionRequest, _, _>({
        let calls=calls.clone();
        move |params, _| {
            calls.lock().expect("calls").push(params.context.only);
            async move {
                let edit = json!({"changes":{(uri("lib/A.java")):[{"range":{
                    "start":{"line":0,"character":9},"end":{"line":0,"character":9}
                },"newText":" int value; "}] }});
                Ok(Some(serde_json::from_value(json!([
                    {"title":"Extract Method","kind":"source.organizeImports","edit":edit},
                    {"title":"Generate","kind":"source.generateUnrelated","edit":edit},
                    {"title":"Generate","kind":"source.generate.","edit":edit},
                    {"title":"Unavailable","kind":"source.generate.accessors","disabled":{"reason":"unavailable"}},
                    {"title":"生成访问器","kind":"source.generate.accessors","edit":edit},
                    {"title":"Override","kind":"source.overrideMethods","edit":edit},
                    {"title":"提取方法","kind":"refactor.extract.function","edit":edit},
                    {"title":"Extract Variable","kind":"refactor.extract.variable","edit":edit}
                ])).expect("code actions")))
            }
        }
    });
    let request = |operation, cx: &mut TestAppContext| {
        fixture.project.update(cx, |project, cx| {
            let anchor = fixture.buffer.read(cx).anchor_after(6);
            project.java_refactor(
                fixture.buffer.clone(),
                anchor..anchor,
                None,
                Invocation::Operation(operation),
                cx,
            )
        })
    };
    let Step::Menu(request_source, candidates) = request(JavaOperation::Generate, cx)
        .await
        .expect("generation menu")
    else {
        panic!("generators require an explicit choice")
    };
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.title.as_str())
            .collect::<Vec<_>>(),
        ["生成访问器", "Override"]
    );
    let selected = candidates.into_iter().next().expect("accessors");
    let preview = cx
        .update(|cx| request_source.choose(selected, cx))
        .await
        .expect("preview generator");
    assert!(matches!(preview, Step::Preview(_)));
    let extraction = request(JavaOperation::ExtractMethod, cx)
        .await
        .expect("method action");
    let Step::Preview(preview) = extraction else {
        panic!("expected a preview")
    };
    assert_eq!(preview.title, "提取方法");
    let missing = request(JavaOperation::IntroduceConstant, cx)
        .await
        .expect("no eligible action");
    assert!(matches!(missing,Step::Menu(_,choices) if choices.is_empty()));
    let kinds = |kind: JavaOperation| {
        Some(
            kind.kinds()
                .iter()
                .map(|value| lsp::CodeActionKind::new(value))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        *calls.lock().expect("requests"),
        [
            kinds(JavaOperation::Generate),
            kinds(JavaOperation::ExtractMethod),
            kinds(JavaOperation::IntroduceConstant)
        ]
    );
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn generated_java_rejects_refactoring_into_a_custom_processor_root(cx: &mut TestAppContext) {
    let fixture = fixture_with_processor(cx, true).await;
    let generated = Path::new(path!("/app/derived/Client.java"));
    assert!(
        fixture
            .project
            .read_with(cx, |project, _| project.is_generated_java(generated))
    );
    let mut edits = rename();
    *edits
        .pointer_mut("/documentChanges/1/textDocument/uri")
        .expect("consumer URI") = json!(uri("derived/Client.java"));
    let error = fixture
        .preview(edits, cx)
        .await
        .err()
        .expect("generated consumer rejected");
    assert!(
        error
            .to_string()
            .contains("Generated files cannot be refactored"),
        "{error:#}"
    );
    fixture.assert_original(cx).await;
    assert_eq!(fixture.fs.load(generated).await.expect("generated file"), B);
    let opened = fixture
        .project
        .update(cx, |project, cx| project.open_local_buffer(generated, cx))
        .await
        .expect("generated buffer");
    assert!(opened.read_with(cx, |buffer, _| buffer.read_only()));
}

#[gpui::test]
async fn generated_java_limits_output_names_to_paths_before_a_known_source_root(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    fixture.project.update(cx, |project, cx| {
        let start = fixture.buffer.read(cx).anchor_after(6);
        let request = JavaRequest::new(project, fixture.buffer.clone(), start..start, None, cx)
            .expect("Java refactoring request");
        let mut unknown = request.root.clone();
        unknown.java = None;
        let root = Path::new(path!("/app"));
        for name in ["build", "target", "out"] {
            let manual = root
                .join("src/java/com/acme")
                .join(name)
                .join("Manual.java");
            request
                .root
                .relative(project, &manual, cx)
                .expect("ordinary package name");
            assert!(unknown.relative(project, &manual, cx).is_err());
            let output = root.join(name).join("classes/Generated.java");
            assert!(request.root.relative(project, &output, cx).is_err());
        }
        assert!(
            request
                .root
                .relative(
                    project,
                    &root.join("src/java/node_modules/Dependency.java"),
                    cx
                )
                .is_err()
        );
    });
}

#[gpui::test]
async fn generated_java_allows_a_handwritten_package_named_generated(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    fixture.project.update(cx, |project, cx| {
        let start = fixture.buffer.read(cx).anchor_after(6);
        let request = JavaRequest::new(project, fixture.buffer.clone(), start..start, None, cx)
            .expect("Java refactoring request");
        let source = Path::new(path!("/app/src/java/com/generated/Manual.java"));
        request
            .root
            .relative(project, source, cx)
            .expect("ordinary package under the Java source root");
        let output = Path::new(path!(
            "/app/target/generated-sources/annotations/Mapper.java"
        ));
        assert!(request.root.relative(project, output, cx).is_err());
    });
}

#[gpui::test]
async fn java_refactoring_rejects_changed_generation_without_an_import(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    let tree = preview.root.id;
    fixture.project.update(cx, |project, cx| {
        let before = project
            .java_project(tree)
            .expect("import")
            .snapshot()
            .cloned();
        project.java_processing_changed(tree, cx);
        let after = project
            .java_project(tree)
            .expect("import")
            .snapshot()
            .cloned();
        assert_eq!(
            before.map(|model| model.revision),
            after.map(|model| model.revision)
        );
    });
    let error = fixture
        .apply(preview, cx)
        .await
        .expect_err("obsolete preview");
    assert!(error.to_string().contains("project changed"), "{error:?}");
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn java_usages_reject_late_results_and_stale_navigation(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let caller =
        lsp::Uri::from_file_path(Path::new(path!("/app/client/Client.java"))).expect("uri");
    fixture
        .server
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| {
            let caller = caller.clone();
            async move {
                Ok(Some(vec![lsp::Location::new(
                    caller,
                    lsp::Range::new(lsp::Position::new(0, 15), lsp::Position::new(0, 16)),
                )]))
            }
        });
    let symbol = fixture.project.update(cx, |project, cx| {
        let anchor = fixture.buffer.read(cx).anchor_after(6);
        project
            .java_symbol(fixture.buffer.clone(), anchor, cx)
            .expect("class")
    });
    let query = |cx: &mut TestAppContext| {
        fixture.project.update(cx, |project, cx| {
            project.java_usages(&symbol, crate::java_project::JavaUsageKind::References, cx)
        })
    };
    let usage = query(cx)
        .await
        .expect("current")
        .project
        .pop()
        .expect("caller");
    let snippets = |cx: &mut TestAppContext, rows| {
        fixture.project.update(cx, |project, cx| {
            project.java_usage_snippets(&symbol, rows, cx)
        })
    };
    let count = |cx: &mut TestAppContext| {
        fixture
            .project
            .read_with(cx, |project, cx| project.opened_buffers(cx).len())
    };
    let opened = count(cx);
    let page = snippets(cx, vec![usage.clone(), usage.clone()])
        .await
        .expect("page");
    let (text, range) = page.first().and_then(Option::as_ref).expect("source");
    assert_eq!(text.get(range.clone()), Some("A"));
    assert_eq!(page.first(), page.last());
    assert_eq!(opened, count(cx), "preview must not open editor buffers");
    assert!(snippets(cx, vec![usage.clone(); 33]).await.is_err());
    let pending = query(cx);
    fixture.project.update(cx, |project, cx| {
        project.java_processing_changed(symbol.worktree_id(), cx)
    });
    assert!(
        pending.await.is_err(),
        "discard response to the old classpath"
    );
    assert!(snippets(cx, vec![usage.clone()]).await.is_err());
    assert!(
        fixture
            .project
            .update(cx, |project, cx| {
                project.open_java_usage(&symbol, usage, cx)
            })
            .await
            .is_err(),
        "do not jump using a stale row"
    );
    let row = query(cx)
        .await
        .expect("requery")
        .project
        .pop()
        .expect("caller");
    fixture
        .fs
        .insert_file(
            Path::new(path!("/app/client/Client.java")).to_path_buf(),
            B.replace("A value", "B value").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    assert!(
        fixture
            .project
            .update(cx, |project, cx| {
                project.open_java_usage(&symbol, row, cx)
            })
            .await
            .is_err(),
        "same-length replacement invalidates the location"
    );
}

#[gpui::test]
async fn java_usages_do_not_preview_private_or_aliased_targets(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    fixture
        .fs
        .insert_symlink(path!("/app/alias"), path!("/app/client").into())
        .await;
    cx.run_until_parked();
    fixture
        .server
        .set_request_handler::<lsp::request::References, _, _>(move |_, _| async move {
            let mut hits = Vec::new();
            for folder in ["client", "alias"] {
                let path = Path::new(path!("/app")).join(folder).join("Client.java");
                hits.push(lsp::Location::new(
                    lsp::Uri::from_file_path(path).expect("uri"),
                    lsp::Range::new(lsp::Position::new(0, 15), lsp::Position::new(0, 16)),
                ));
            }
            Ok(Some(hits))
        });
    let symbol = fixture.project.update(cx, |project, cx| {
        let anchor = fixture.buffer.read(cx).anchor_after(6);
        project
            .java_symbol(fixture.buffer.clone(), anchor, cx)
            .expect("class")
    });
    let query = |cx: &mut TestAppContext| {
        fixture.project.update(cx, |project, cx| {
            project.java_usages(&symbol, crate::java_project::JavaUsageKind::References, cx)
        })
    };
    let results = query(cx).await.expect("references");
    assert_eq!(results.project.len(), 1);
    assert!(results.is_partial());
    let row = results.project.into_iter().next().expect("visible caller");
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |user| {
            user.project.worktree.private_files =
                Some(serde_json::from_value(json!(["**/Client.java"])).expect("settings"));
        })
    });
    assert!(
        fixture
            .project
            .update(cx, |project, cx| project.open_java_usage(&symbol, row, cx))
            .await
            .is_err()
    );
    let hidden = query(cx).await.expect("restricted references");
    assert!(hidden.project.is_empty() && hidden.is_partial());
}

#[gpui::test]
async fn java_refactoring_rejects_a_pending_build_sync_even_with_a_snapshot(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    let tree = preview.root.id;
    fixture
        .fs
        .insert_file(
            Path::new(path!("/app/pom.xml")).to_path_buf(),
            b"<project/>".to_vec(),
        )
        .await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    fixture.project.read_with(cx, |project, _| {
        assert!(
            project
                .java_project(tree)
                .expect("stored import")
                .snapshot()
                .is_some()
        );
        assert_eq!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::AwaitingBuildSync
        );
    });
    assert!(fixture.apply(preview, cx).await.is_err());
    assert!(fixture.preview(rename(), cx).await.is_err());
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn rename_preview_cancel_then_commit_and_undo(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let make_preview = |cx: &mut TestAppContext| {
        fixture
            .server
            .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(|_, _| async {
                Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                    lsp::Position::new(0, 6),
                    lsp::Position::new(0, 7),
                ))))
            });
        fixture
            .server
            .set_request_handler::<Rename, _, _>(|params, _| async move {
                assert_eq!(params.new_name, "Renamed");
                Ok(Some(rename()))
            });
        fixture.project.update(cx, |project, cx| {
            let start = fixture.buffer.read(cx).anchor_after(6);
            project.java_refactor(
                fixture.buffer.clone(),
                start..start,
                None,
                Invocation::Rename("Renamed".into()),
                cx,
            )
        })
    };
    let Step::Preview(plan) = make_preview(cx).await.expect("JDT rename") else {
        panic!("preview")
    };
    assert_eq!(plan.files.len(), 3);
    drop(plan);
    fixture.assert_original(cx).await;
    let Step::Preview(plan) = make_preview(cx).await.expect("JDT rename") else {
        panic!("preview")
    };
    fixture.apply(plan, cx).await.expect("commit");
    assert_eq!(
        fixture
            .fs
            .load(Path::new(path!("/app/client/Client.java")))
            .await
            .expect("client"),
        "class Client { Renamed value; String text = \"A\"; }\n"
    );
    assert_eq!(
        fixture
            .fs
            .load(Path::new(path!("/app/spring/beans.xml")))
            .await
            .expect("XML"),
        "<bean class=\"Renamed\"/>"
    );
    fixture.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "class Renamed {}\n");
        assert!(!buffer.is_dirty());
        assert_eq!(
            buffer.file().expect("renamed").path().file_name(),
            Some("Renamed.java")
        );
    });
    let Step::Preview(inverse) = fixture
        .project
        .update(cx, |project, cx| project.java_undo_preview(cx))
        .await
        .expect("inverse")
    else {
        panic!("undo preview")
    };
    assert!(inverse.undo);
    fixture.apply(inverse, cx).await.expect("undo");
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn second_file_interruption_recovers_without_history(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let mut preview = fixture.preview(rename(), cx).await.expect("preview");
    Arc::get_mut(&mut preview).expect("unique").fail_after = Some(2);
    let error = fixture.apply(preview, cx).await.expect_err("interrupt");
    assert!(error.to_string().contains("Simulated"), "{error:?}");
    fixture.assert_original(cx).await;
    assert!(
        fixture
            .project
            .update(cx, |project, cx| project.java_undo_preview(cx))
            .await
            .is_err()
    );
}

#[gpui::test]
async fn changed_consumer_or_occupied_destination_rejects_whole_batch(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    let client = Path::new(path!("/app/client/Client.java"));
    fixture
        .fs
        .insert_file(client.to_owned(), b"external edit".to_vec())
        .await;
    assert!(fixture.apply(preview, cx).await.is_err());
    assert_eq!(
        fixture.fs.load(client).await.expect("external"),
        "external edit"
    );
    fixture
        .fs
        .insert_file(client.to_owned(), B.as_bytes().to_owned())
        .await;
    cx.run_until_parked();
    let preview = fixture.preview(rename(), cx).await.expect("preview again");
    let target = Path::new(path!("/app/lib/Renamed.java"));
    fixture
        .fs
        .insert_file(target.to_owned(), b"occupied".to_vec())
        .await;
    assert!(fixture.apply(preview, cx).await.is_err());
    assert_eq!(fixture.fs.load(target).await.expect("occupied"), "occupied");
    assert_eq!(
        fixture
            .fs
            .load(Path::new(path!("/app/lib/A.java")))
            .await
            .expect("original"),
        A
    );
}

#[gpui::test]
async fn jdt_unsolicited_workspace_edit_is_rejected(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let params = serde_json::from_value(json!({"edit":rename()})).expect("request");
    let reply = fixture
        .server
        .request::<lsp::request::ApplyWorkspaceEdit>(params, Duration::from_secs(10))
        .await
        .into_response()
        .expect("response");
    assert!(!reply.applied);
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn class_rename_requires_the_file_operation_even_when_all_text_edits_exist(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    fixture
        .server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(|_, _| async {
            Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                lsp::Position::new(0, 6),
                lsp::Position::new(0, 7),
            ))))
        });
    fixture
        .server
        .set_request_handler::<Rename, _, _>(|_, _| async {
            let mut edit = rename();
            edit["documentChanges"]
                .as_array_mut()
                .expect("operations")
                .pop();
            Ok(Some(edit))
        });
    let result = fixture
        .project
        .update(cx, |project, cx| {
            let start = fixture.buffer.read(cx).anchor_after(6);
            project.java_refactor(
                fixture.buffer.clone(),
                start..start,
                None,
                Invocation::Rename("Renamed".into()),
                cx,
            )
        })
        .await;
    assert!(result.is_err());
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn dirty_target_and_post_preview_buffer_edits_do_not_get_saved(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    fixture
        .buffer
        .update(cx, |buffer, cx| buffer.append(" ", cx));
    assert!(fixture.apply(preview, cx).await.is_err());
    assert!(fixture.preview(rename(), cx).await.is_err());
    assert_eq!(
        fixture
            .fs
            .load(Path::new(path!("/app/lib/A.java")))
            .await
            .expect("original"),
        A
    );
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        format!("{A} ")
    );
}

#[gpui::test]
async fn interface_creation_and_edit_undo_as_one_change(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let mut edit = rename();
    let operations = edit["documentChanges"].as_array_mut().expect("operations");
    operations.truncate(1);
    operations.push(json!({"kind":"create","uri":uri("lib/Renamed.java"),"options":{"overwrite":false,"ignoreIfExists":true}}));
    operations.push(json!({"textDocument":{"uri":uri("lib/Renamed.java"),"version":null},"edits":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},"newText":"interface Contract {}\n"}]}));
    let preview = fixture.preview(edit, cx).await.expect("create preview");
    fixture.apply(preview, cx).await.expect("apply interface");
    assert!(
        fixture
            .fs
            .is_file(Path::new(path!("/app/lib/Renamed.java")))
            .await
    );
    let Step::Preview(undo) = fixture
        .project
        .update(cx, |project, cx| project.java_undo_preview(cx))
        .await
        .expect("inverse")
    else {
        panic!("undo preview")
    };
    fixture.apply(undo, cx).await.expect("undo");
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn undo_never_overwrites_a_subsequent_change(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    fixture.apply(preview, cx).await.expect("commit");
    let Step::Preview(undo) = fixture
        .project
        .update(cx, |project, cx| project.java_undo_preview(cx))
        .await
        .expect("inverse")
    else {
        panic!("undo preview")
    };
    let path = Path::new(path!("/app/client/Client.java"));
    fixture
        .fs
        .insert_file(path.to_owned(), b"another author".to_vec())
        .await;
    assert!(fixture.apply(undo, cx).await.is_err());
    assert_eq!(
        fixture.fs.load(path).await.expect("newer client"),
        "another author"
    );
    assert!(
        fixture
            .fs
            .is_file(Path::new(path!("/app/lib/Renamed.java")))
            .await
    );
}

#[test]
fn refuses_unverifiable_output_before_writing_a_single_file() -> Result<()> {
    let path = PathBuf::from(path!("/app/lib/A.java"));
    for (before, after) in [
        ("ab".to_owned(), "z".repeat(disk::LIMIT as usize)),
        ("x\u{feff}class A {}".to_owned(), String::new()),
    ] {
        let plan = Plan::parse(
            Path::new(path!("/app")),
            json!({"changes":{uri("lib/A.java"):[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"newText":after}]}}),
        )?;
        assert!(
            plan.build(&BTreeMap::from([(
                path.clone(),
                Input {
                    text: before,
                    version: None
                }
            )]))
            .is_err()
        );
    }
    Ok(())
}

#[gpui::test]
async fn refactoring_blocks_inflight_saves_and_revoked_trust(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    fixture
        .project
        .update(cx, |project, cx| {
            let store = project.buffer_store().clone();
            let save = store.update(cx, |store, cx| {
                store.save_buffer(fixture.buffer.clone(), cx)
            });
            let result = preview.reserve(project, cx);
            assert!(result.is_err());
            save
        })
        .await
        .expect("save");
    cx.run_until_parked();
    let preview = fixture.preview(rename(), cx).await.expect("second preview");
    let (worktrees, tree) = fixture.project.read_with(cx, |project, cx| {
        (
            project.worktree_store(),
            project.worktrees(cx).next().expect("tree").read(cx).id(),
        )
    });
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.restrict(
                    worktrees.downgrade(),
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                )
            })
    });
    cx.run_until_parked();
    assert!(fixture.apply(preview, cx).await.is_err());
    fixture.assert_original(cx).await;
}

#[gpui::test]
#[ignore = "requires the T08 isolated Maven fixture and JDT LS recordings"]
async fn replay_compiled_jdt_refactorings_on_disk(cx: &mut TestAppContext) {
    check_maven_sources(cx)
        .await
        .expect("JDT changes must match compiled sources and fully roll back");
}

async fn check_maven_sources(cx: &mut TestAppContext) -> Result<()> {
    use sha2::{Digest as _, Sha256};
    cx.executor().allow_parking();
    let data =
        PathBuf::from(std::env::var_os("LUMA_REFACTOR_REPORTS").context("Missing probe output")?);
    let fixture =
        PathBuf::from(std::env::var_os("LUMA_REFACTOR_FIXTURE").context("Missing fixture")?);
    let report = |name: &str| -> Result<Value> {
        Ok(serde_json::from_slice(&std::fs::read(
            data.join(format!("{name}.json")),
        )?)?)
    };
    let first = report("maven")?;
    let second = report("maven-followup")?;
    let verified = report("verified")?;
    let fs = fs::RealFs::new(None, cx.executor());
    let baseline = first["baseline"].as_object().context("Missing baseline")?;
    let mut count = 0;
    for case in verified["maven"]["positive"]
        .as_array()
        .context("Missing cases")?
    {
        let name = case.as_str().context("Case name")?;
        ensure!(
            name.bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
        );
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let base = lsp::Uri::from_file_path(&root)
            .ok()
            .context("Temporary URI")?;
        let read = |key: &str| -> Result<Value> {
            Ok(serde_json::from_str(
                &std::fs::read_to_string(data.join(format!("{key}.json")))?.replace(
                    "file:///fixture/",
                    &format!("{}/", base.as_str().trim_end_matches('/')),
                ),
            )?)
        };
        let mut paths = BTreeSet::new();
        for (path, hash) in baseline {
            if !path.ends_with(".java") {
                continue;
            }
            ensure!(
                Path::new(path)
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            );
            let bytes = std::fs::read(fixture.join(path))?;
            ensure!(
                format!("{:x}", Sha256::digest(&bytes)) == *hash,
                "Unexpected fixture source"
            );
            let path = root.join(path);
            let parent = path.parent().context("Missing parent")?;
            std::fs::create_dir_all(parent.join("internal"))?;
            std::fs::write(&path, bytes)?;
            paths.insert(path);
        }
        let mut edits = match name {
            "signature-reordered" => vec![read("signature-pair")?],
            "inline-private" => vec![read("extract-method")?],
            "inline-local" => vec![read("extract-variable")?],
            "two-fields-edit" => vec![
                read("standard")?["tests"]
                    .as_object()
                    .context("standard")?
                    .iter()
                    .find(|(key, test)| {
                        key.starts_with("expression-")
                            && test["result"]["kind"] == "refactor.extract.field"
                            && test["result"]["edit"].is_object()
                    })
                    .context("Extract field")?
                    .1["result"]["edit"]
                    .clone(),
            ],
            _ => Vec::new(),
        };
        edits.push(read(name)?);
        let mut applied = Vec::new();
        for edit in edits {
            let plan = Plan::parse(&root, edit).with_context(|| format!("Parsing {name}"))?;
            let mut inputs = BTreeMap::new();
            let mut identities = BTreeMap::new();
            for path in plan.paths() {
                if let Some((text, identity)) = disk::read(fs.as_ref(), &root, path).await? {
                    inputs.insert(
                        path.to_owned(),
                        Input {
                            text,
                            version: None,
                        },
                    );
                    identities.insert(path.to_owned(), identity);
                }
            }
            let changes = plan
                .build(&inputs)
                .with_context(|| format!("Building {name}"))?;
            let mut journal = disk::Journal::new(fs.clone(), root.clone().into());
            let mut original = Vec::new();
            for (index, change) in changes.iter().enumerate() {
                let identity = change
                    .old_path
                    .as_ref()
                    .and_then(|path| identities.get(path));
                let permissions = identity.and_then(|identity| identity.permissions.clone());
                original.push(identity.cloned());
                journal
                    .write(index, change, identity, permissions)
                    .await
                    .with_context(|| format!("Applying {name}"))?;
                if let Some(old) = &change.old_path {
                    paths.remove(old);
                }
                if let Some(new) = &change.new_path {
                    paths.insert(new.clone());
                }
            }
            applied.push((journal, changes, original));
        }
        let expected = first["runs"].get(name).unwrap_or(&second["runs"][name]);
        ensure!(
            expected["status"] == 0,
            "Expected successful Maven compilation"
        );
        let hashes = expected["hashes"]
            .as_object()
            .context("Expected Maven hashes")?;
        assert_eq!(
            paths.len(),
            hashes.keys().filter(|path| path.ends_with(".java")).count()
        );
        for path in paths {
            let relative = path
                .strip_prefix(&root)?
                .to_string_lossy()
                .replace('\\', "/");
            assert_eq!(
                hashes.get(&relative),
                Some(&json!(format!(
                    "{:x}",
                    Sha256::digest(std::fs::read(&path)?)
                ))),
                "{name} {relative}"
            );
        }
        for (journal, changes, original) in applied.into_iter().rev() {
            journal.rollback(&changes, &original).await?;
        }
        for (path, hash) in baseline.iter().filter(|(path, _)| path.ends_with(".java")) {
            assert_eq!(
                &json!(format!(
                    "{:x}",
                    Sha256::digest(std::fs::read(root.join(path))?)
                )),
                hash
            );
        }
        count += 1;
        println!("{name} · matched compiled sources and restored original");
    }
    assert_eq!(count, 21);
    // The application scans a broader package than the library's test entry.
    // Combining them would hide the service move that broke MyServiceTest.
    let app = [String::from("com.example.multimodule")];
    let tests = [String::from("com.example.multimodule.service")];
    let contexts = [
        (Path::new("DemoApplication.java"), app.as_slice()),
        (Path::new("MyServiceTest.java"), tests.as_slice()),
    ];
    for (name, expected) in [
        ("constructor-edit", Some("String")),
        ("constructor-signature-edit", Some("boolean")),
        ("move-edit", Some("MyServiceTest.java")),
        ("move-child", None),
    ] {
        let raw = std::fs::read_to_string(data.join(format!("{name}.json")))?;
        let base = lsp::Uri::from_file_path(&fixture)
            .ok()
            .context("Fixture URI")?;
        let edit = serde_json::from_str(&raw.replace(
            "file:///fixture/",
            &format!("{}/", base.as_str().trim_end_matches('/')),
        ))?;
        let plan = Plan::parse(&fixture, edit)?;
        let mut inputs = BTreeMap::new();
        for path in plan.paths() {
            if path.is_file() {
                inputs.insert(
                    path.to_owned(),
                    Input {
                        text: std::fs::read_to_string(path)?,
                        version: None,
                    },
                );
            }
        }
        let changes = plan.build(&inputs)?;
        let component = changes
            .iter()
            .find(|change| {
                change.old_path.as_deref().is_some_and(|path| {
                    path.ends_with("MyService.java") || path.ends_with("ServiceProperties.java")
                })
            })
            .context("Expected component edit")?;
        let risks = impact::bean_risks(component, &contexts);
        if let Some(expected) = expected {
            ensure!(
                risks.iter().any(|risk| risk.contains(expected)),
                "Missing {name} risk: {risks:?}"
            );
            ensure!(
                !risks
                    .iter()
                    .any(|risk| risk.contains("DemoApplication.java")),
                "Application scan still covers the component"
            );
        } else {
            ensure!(risks.is_empty(), "Moving to a child package is covered");
        }
        println!("{name} · checked component impact against recorded edit");
    }
    Ok(())
}

#[gpui::test]
async fn generic_jdt_quickfix_cannot_smuggle_a_resource_rename(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let result = fixture
        .project
        .update(cx, |project, cx| {
            let start = fixture.buffer.read(cx).anchor_after(6);
            let symbol = project
                .java_symbol(fixture.buffer.clone(), start, cx)
                .expect("JDT binding");
            let action = crate::CodeAction {
                server_id: symbol.server_id(),
                range: start..start,
                resolved: true,
                lsp_action: crate::LspAction::Action(Box::new(
                    serde_json::from_value(
                        json!({"title":"Quick fix","kind":"quickfix","edit":rename()}),
                    )
                    .expect("code action"),
                )),
            };
            project.apply_code_action(fixture.buffer.clone(), action, true, cx)
        })
        .await;
    assert!(result.is_err());
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn rollback_cannot_unlink_an_atomic_save_while_checking_the_published_file(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    let original = fixture.preview(rename(), cx).await.expect("preview");
    let (index, change) = original
        .changes
        .iter()
        .enumerate()
        .find(|(_, change)| change.old_path != change.new_path)
        .expect("rename");
    let fs = fixture.fs.clone();
    let mut journal = disk::Journal::new(fs.clone(), original.root.path.clone());
    let identity = journal
        .write(index, change, original.before[index].as_ref(), None)
        .await
        .expect("publish")
        .expect("published file");
    let target = change.new_path.as_ref().expect("target");
    let staged = target.with_file_name(".editor-save");
    fs.insert_file(&staged, change.after.as_bytes().to_vec())
        .await;
    let saved = fs
        .metadata(&staged)
        .await
        .expect("metadata")
        .expect("staged file");
    assert_ne!(identity.inode, saved.inode);
    fs.before_load_bytes(
        target,
        Box::pin({
            let fs = fs.clone();
            let target = target.clone();
            async move {
                fs.rename(
                    &staged,
                    &target,
                    fs::RenameOptions {
                        overwrite: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("another editor saved the same text");
            }
        }),
    );
    let result = journal.rollback(&original.changes, &original.before).await;
    assert_eq!(
        fs.metadata(target)
            .await
            .expect("destination")
            .map(|file| file.inode),
        Some(saved.inode),
        "rollback removed a file published by another editor"
    );
    assert!(result.is_err(), "a retained external edit must be reported");
    assert_eq!(
        fs.load(change.old_path.as_ref().expect("source"))
            .await
            .expect("restored"),
        A
    );
}

#[gpui::test]
async fn rollback_preserves_concurrent_writers_and_the_last_recoverable_copy(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    let original = fixture.preview(rename(), cx).await.expect("preview");
    let (index, change) = original
        .changes
        .iter()
        .enumerate()
        .find(|(_, change)| change.old_path != change.new_path)
        .expect("rename");
    let fs = fixture.fs.clone();
    let mut journal = disk::Journal::new(fs.clone(), original.root.path.clone());
    journal
        .write(index, change, original.before[index].as_ref(), None)
        .await
        .expect("publish");
    let target = change.new_path.as_ref().expect("target");
    fs.write(target, b"changed outside Luma")
        .await
        .expect("external writer");
    assert!(
        journal
            .rollback(&original.changes, &original.before)
            .await
            .is_err()
    );
    assert_eq!(
        fs.load(target).await.expect("external"),
        "changed outside Luma"
    );
    assert_eq!(
        fs.load(change.old_path.as_ref().expect("source"))
            .await
            .expect("recovered"),
        A
    );
}

#[gpui::test]
async fn explicit_close_of_the_preview_consumer_does_not_interrupt_publication(
    cx: &mut TestAppContext,
) {
    let fixture = fixture(cx).await;
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    let operation = fixture.project.update(cx, |project, cx| {
        project.apply_java_refactoring(preview, cx)
    });
    drop(operation);
    cx.run_until_parked();
    assert_eq!(
        fixture
            .fs
            .load(Path::new(path!("/app/lib/Renamed.java")))
            .await
            .expect("completed"),
        "class Renamed {}\n"
    );
    assert_eq!(
        fixture.buffer.read_with(cx, |buffer, _| buffer.text()),
        "class Renamed {}\n"
    );
    assert!(
        fixture
            .project
            .update(cx, |project, cx| project.java_undo_preview(cx))
            .await
            .is_ok()
    );
}

async fn switch_branch(fixture: &Fixture, name: &str, cx: &mut TestAppContext) {
    let dot_git = Path::new(path!("/app/.git"));
    if !fixture.fs.is_dir(dot_git).await {
        fixture
            .fs
            .create_dir(dot_git)
            .await
            .expect("test repository");
    }
    fixture
        .fs
        .insert_file(
            dot_git.join("HEAD"),
            format!("ref: refs/heads/{name}\n").into_bytes(),
        )
        .await;
    fixture.fs.set_branch_name(dot_git, Some(name));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    fixture
        .project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();
    fixture.project.read_with(cx, |project, cx| {
        let repository = project
            .repositories(cx)
            .values()
            .next()
            .expect("test repository")
            .read(cx);
        assert_eq!(
            repository.branch.as_ref().map(|branch| branch.name()),
            Some(name)
        );
    });
}

#[gpui::test]
async fn java_preview_does_not_follow_or_revive_across_branch_changes(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    switch_branch(&fixture, "main", cx).await;
    let first = fixture.preview(rename(), cx).await.expect("main preview");
    switch_branch(&fixture, "review", cx).await;
    assert!(fixture.apply(first.clone(), cx).await.is_err());
    fixture.assert_original(cx).await;
    switch_branch(&fixture, "main", cx).await;
    assert!(fixture.apply(first, cx).await.is_err());
    fixture.assert_original(cx).await;
    let refreshed = fixture.preview(rename(), cx).await.expect("fresh preview");
    fixture
        .apply(refreshed, cx)
        .await
        .expect("apply fresh preview");
    switch_branch(&fixture, "review", cx).await;
    assert!(
        fixture
            .project
            .update(cx, |project, cx| project.java_undo_preview(cx))
            .await
            .is_err()
    );
    assert!(
        fixture
            .fs
            .is_file(Path::new(path!("/app/lib/Renamed.java")))
            .await
    );
}

#[gpui::test]
async fn java_request_rejects_new_source_generation_after_edit_undo(cx: &mut TestAppContext) {
    let fixture = fixture(cx).await;
    let consumer = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/app/client/Client.java"), cx)
        })
        .await
        .expect("consumer");
    let request = fixture
        .project
        .update(cx, |project, cx| {
            let anchor = fixture.buffer.read(cx).anchor_after(6);
            JavaRequest::new(project, fixture.buffer.clone(), anchor..anchor, None, cx)
        })
        .expect("initial request");
    consumer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "\n")], None, cx);
        buffer.finalize_last_transaction();
        assert!(buffer.undo(cx).is_some());
        assert!(!buffer.is_dirty());
    });
    cx.run_until_parked();
    assert!(request.current(&mut cx.to_async()).is_err());
    fixture.assert_original(cx).await;
}

#[gpui::test]
async fn java_refactoring_rolls_back_when_another_source_changes_during_publication(
    cx: &mut TestAppContext,
) {
    use futures::{channel::oneshot, future};
    let fixture = fixture(cx).await;
    let path = Path::new(path!("/app/client/Other.java"));
    fixture
        .fs
        .insert_file(path, b"class Other {}\n".to_vec())
        .await;
    let peer = fixture
        .project
        .update(cx, |project, cx| project.open_local_buffer(path, cx))
        .await
        .expect("another source");
    cx.run_until_parked();
    let preview = fixture.preview(rename(), cx).await.expect("preview");
    let (paused, waiting) = oneshot::channel();
    let (allow, resume) = oneshot::channel();
    let destination = Path::new(path!("/app/lib/Renamed.java"));
    fixture.fs.before_load_bytes(
        destination,
        Box::pin(async move {
            paused.send(()).expect("new name published");
            resume.await.expect("resume publication");
        }),
    );
    let request = fixture.project.update(cx, |project, cx| {
        project.apply_java_refactoring(preview, cx)
    });
    let request = match future::select(waiting, request).await {
        future::Either::Left((result, request)) => {
            result.expect("observe rename");
            request
        }
        future::Either::Right((result, _)) => panic!("transaction completed early: {result:?}"),
    };
    assert!(fixture.fs.is_file(destination).await);
    peer.update(cx, |buffer, cx| {
        buffer.edit([(13..13, " A reference; ")], None, cx);
        buffer.finalize_last_transaction();
    });
    cx.run_until_parked();
    allow.send(()).expect("release");
    assert!(
        request.await.is_err(),
        "a new caller was added to an unplanned file"
    );
    cx.run_until_parked();
    fixture.assert_original(cx).await;
    peer.read_with(cx, |buffer, _| {
        assert!(buffer.is_dirty());
        assert_eq!(buffer.text(), "class Other { A reference; }\n");
    });
    assert!(
        fixture
            .project
            .update(cx, |project, cx| project.java_undo_preview(cx))
            .await
            .is_err()
    );
}
