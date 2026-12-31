mod hierarchy_replay;
mod limits;
#[cfg(unix)]
mod navigation_replay;

use super::*;
use crate::{
    lsp_store::OpenLspBufferHandle,
    trusted_worktrees::{self, PathTrust},
};
use fs::FakeFs;
use gpui::TestAppContext;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use util::path;

struct RawDefinition;
impl request::Request for RawDefinition {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = request::GotoDefinition::METHOD;
}

struct RustLaunch<'a> {
    cargo: &'a Value,
    adapter: Option<Value>,
}

impl<'a> RustLaunch<'a> {
    fn new(cargo: &'a Value) -> Self {
        Self {
            cargo,
            adapter: None,
        }
    }
}

struct Fixture {
    project: Entity<Project>,
    source: Entity<Buffer>,
    server: lsp::FakeLanguageServer,
    _registration: OpenLspBufferHandle,
}

fn uri(file: &str) -> String {
    lsp::Uri::from_file_path(Path::new(path!("/trace")).join(file))
        .expect("file URI")
        .as_str()
        .to_owned()
}

fn span(line: u32, start: u32, end: u32) -> lsp::Range {
    lsp::Range::new(
        lsp::Position::new(line, start),
        lsp::Position::new(line, end),
    )
}

impl Fixture {
    async fn new(typescript: bool, cx: &mut TestAppContext) -> Self {
        Self::setup(typescript, false, cx).await
    }

    async fn setup(typescript: bool, values: bool, cx: &mut TestAppContext) -> Self {
        Self::with_files(typescript, values, &[], cx).await
    }

    async fn with_files(
        typescript: bool,
        values: bool,
        files: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> Self {
        Self::at(
            typescript,
            values,
            files,
            if typescript { "app.ts" } else { "lib.rs" },
            false,
            cx,
        )
        .await
    }

    async fn at(
        typescript: bool,
        values: bool,
        files: &[(&str, &str)],
        origin: &str,
        corpus: bool,
        cx: &mut TestAppContext,
    ) -> Self {
        Self::configured(typescript, values, files, origin, corpus, None, cx).await
    }

    async fn configured(
        typescript: bool,
        values: bool,
        files: &[(&str, &str)],
        origin: &str,
        corpus: bool,
        rust: Option<RustLaunch<'_>>,
        cx: &mut TestAppContext,
    ) -> Self {
        use fs::Fs as _;
        cx.update(|cx| {
            let mut settings = SettingsStore::test(cx);
            settings.update_user_settings(cx, |user| {
                if let Some(launch) = &rust {
                    user.project
                        .lsp
                        .0
                        .entry("rust-analyzer".into())
                        .or_default()
                        .initialization_options = Some(json!({"cargo":launch.cargo}));
                }
                if corpus {
                    user.project.worktree.file_scan_depth = Some(0);
                }
                user.project.worktree.file_scan_exclusions = Some(
                    serde_json::from_value(json!(["**/omitted-package"]))
                        .expect("excluded directory"),
                );
                user.project.worktree.private_files =
                    Some(serde_json::from_value(json!(["**/hidden.rs"])).expect("private file"))
            });
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let root = Path::new(path!("/trace"));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root,json!({
            "lib.rs":"trait Cost {}\nstruct Item;\nimpl Cost for Item {}\nmacro_rules! bill { () => { 1 } }\nfn use_it<T: Cost>() { bill!(); }",
            "hidden.rs":"pub struct Hidden;",
            "outside.rs":"😀item",
            "app.ts":"import { charge } from './index';\ncharge();",
            "index.ts":"export { total as charge } from './policy';",
            "policy.ts":"export function total() {}"
        })).await;
        if values {
            for (path, contents) in [("lib.rs", QUOTE), ("calc.rs", PRICE), ("math.rs", SCALE)] {
                fs.insert_file(&root.join(path), contents.as_bytes().to_vec())
                    .await;
            }
        }
        for (path, contents) in files {
            let file = root.join(path);
            fs.create_dir(file.parent().expect("parent"))
                .await
                .expect("directories");
            fs.insert_file(file, contents.as_bytes().to_vec()).await;
        }
        #[cfg(unix)]
        if corpus {
            add_replay_corpus(&fs, root).await;
        }
        fs.insert_file(path!("/external.rs"), b"external".to_vec())
            .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let language = if typescript {
            Arc::new(Language::new(
                LanguageConfig {
                    name: "TypeScript".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["ts".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                values.then(|| language::tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            ))
        } else {
            language::rust_lang()
        };
        let mut servers = project.read_with(cx, |project, cx| {
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            let name = language.name();
            project.languages().add(language);
            if typescript && values {
                project.languages().add(Arc::new(Language::new(
                    LanguageConfig {
                        name: "TSX".into(),
                        matcher: Arc::new(LanguageMatcher {
                            path_suffixes: vec!["tsx".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(language::tree_sitter_typescript::LANGUAGE_TSX.into()),
                )));
                project.languages().register_fake_lsp_adapter(
                    "TSX",
                    FakeLspAdapter {
                        name: "origin-server",
                        ..Default::default()
                    },
                );
            }
            let servers = project.languages().register_fake_lsp(
                name,
                FakeLspAdapter {
                    name: if rust.is_some() {
                        "rust-analyzer"
                    } else {
                        "origin-server"
                    },
                    initialization_options: rust.and_then(|launch| launch.adapter),
                    capabilities: lsp::ServerCapabilities {
                        text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                            lsp::TextDocumentSyncKind::INCREMENTAL,
                        )),
                        definition_provider: Some(lsp::OneOf::Left(true)),
                        references_provider: values.then_some(lsp::OneOf::Left(true)),
                        call_hierarchy_provider: corpus
                            .then_some(lsp::CallHierarchyServerCapability::Simple(true)),
                        implementation_provider: (!typescript || values)
                            .then_some(lsp::ImplementationProviderCapability::Simple(true)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            (tree, project.worktree_store(), servers)
        });
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &servers.1,
                        [PathTrust::Worktree(servers.0)].into_iter().collect(),
                        cx,
                    )
                })
        });
        let (source, registration) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(root.join(origin), cx)
            })
            .await
            .expect("source");
        let server = servers.2.next().await.expect("language server");
        server.set_request_handler::<RawDefinition, _, _>(|_, _| async { Ok(Value::Null) });
        if !typescript {
            server.set_request_handler::<request::GotoImplementation, _, _>(|_, _| async {
                Ok(None)
            });
        }
        cx.run_until_parked();
        Self {
            project,
            source,
            server,
            _registration: registration,
        }
    }

    fn trace(&self, offset: usize, cx: &mut TestAppContext) -> Task<Result<SymbolTrace>> {
        self.project.update(cx, |project, cx| {
            project.trace_symbol_origins(
                self.source.clone(),
                self.source.read(cx).anchor_after(offset),
                cx,
            )
        })
    }
}

#[gpui::test]
async fn semantic_rust_impl_and_macro_keep_distinct_origins(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|params, _| async move {
            let range = if params["position"]["character"].as_u64().expect("cursor") > 20 {
                span(3, 13, 17)
            } else {
                span(0, 6, 10)
            };
            Ok(json!({"uri":uri("lib.rs"),"range":range}))
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|params, _| async move {
            Ok(
                (params.text_document_position_params.position.character < 20).then(|| {
                    lsp::GotoDefinitionResponse::Scalar(lsp::Location::new(
                        params.text_document_position_params.text_document.uri,
                        span(2, 5, 9),
                    ))
                }),
            )
        });
    let text = fixture.source.read_with(cx, |buffer, _| buffer.text());
    let result = fixture
        .trace(text.rfind("Cost").expect("trait"), cx)
        .await
        .expect("trace");
    let macros = fixture
        .trace(text.rfind("bill").expect("macro"), cx)
        .await
        .expect("trace");
    cx.read(|cx| {
        let rows = result.origins(&fixture.project, cx).expect("current");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.kinds.contains(&OriginKind::Implementation))
        );
        let item = macros
            .origins(&fixture.project, cx)
            .expect("macro")
            .first()
            .expect("location");
        assert_eq!(
            item.location
                .range
                .start
                .to_point_utf16(fixture.source.read(cx))
                .row,
            3
        );
    });
}

#[gpui::test]
async fn semantic_typescript_alias_reexport_expires_after_target_edit(cx: &mut TestAppContext) {
    let fixture = Fixture::new(true, cx).await;
    fixture.server.set_request_handler::<RawDefinition,_,_>(|_,_|async{
        Ok(json!([
            {"targetUri":uri("index.ts"),"targetRange":span(0,0,42),"targetSelectionRange":span(0,18,24)},
            {"targetUri":uri("policy.ts"),"targetRange":span(0,0,26),"targetSelectionRange":span(0,16,21)}
        ]))
    });
    let result = fixture.trace(9, cx).await.expect("trace");
    let target = cx.read(|cx| {
        let rows = result.origins(&fixture.project, cx).expect("current");
        let names = rows
            .iter()
            .map(|row| {
                row.location
                    .buffer
                    .read(cx)
                    .text_for_range(row.location.range.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["charge", "total"]);
        rows.first().expect("barrel").location.buffer.clone()
    });
    target.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// moved\n")], None, cx)
    });
    assert!(!cx.read(|cx| result.current(&fixture.project, cx)));
}

#[gpui::test]
async fn semantic_private_external_and_invalid_utf16_never_open_buffers(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let _watchers = cx.update(|cx| {
        let store = fixture.project.read(cx).buffer_store().clone();
        (
            cx.subscribe(
                &store,
                |_, event: &crate::buffer_store::BufferStoreEvent, _| {
                    assert!(
                        !matches!(event, crate::buffer_store::BufferStoreEvent::BufferAdded(_)),
                        "a rejected URI must never open a transient buffer"
                    );
                },
            ),
            cx.subscribe(&fixture.project, |_, event: &Event, _| {
                assert!(
                    !matches!(event, Event::WorktreeAdded(_)),
                    "a rejected URI must never create an invisible worktree"
                );
            }),
        )
    });
    fixture.server.set_request_handler::<RawDefinition,_,_>(|_,_|async{
        Ok(json!([
            {"uri":uri("hidden.rs"),"range":span(0,11,17)},
            {"uri":lsp::Uri::from_file_path(path!("/external.rs")).expect("external URI"),"range":span(0,0,8)},
            {"uri":uri("outside.rs"),"range":span(0,1,6)},
            {"uri":uri("outside.rs"),"range":span(0,2,180)},
            {"uri":uri("outside.rs").replace("outside.rs","%2e%2e/trace/outside.rs"),"range":span(0,2,6)},
            {"uri":uri("lib.rs"),"range":span(0,6,10)}
        ]))
    });
    let result = fixture.trace(6, cx).await.expect("trace");
    cx.read(|cx| {
        assert_eq!(
            fixture.project.read(cx).worktrees(cx).count(),
            1,
            "no implicit external worktree"
        );
        assert_eq!(
            fixture.project.read(cx).opened_buffers(cx).len(),
            1,
            "filter before opening"
        );
        assert_eq!(
            result.origins(&fixture.project, cx).expect("current").len(),
            1
        );
        assert!(result.gaps().contains(&TraceGap::Filtered));
    });
}

#[gpui::test]
async fn semantic_repeated_overflow_target_never_enters_the_file_budget(cx: &mut TestAppContext) {
    fn locations() -> Vec<lsp::Location> {
        (0..MAX_FILES)
            .map(|index| format!("{index:03}.rs"))
            .chain(std::iter::once("lib.rs".to_owned()))
            .map(|file| lsp::Location::new(uri(&file).parse().expect("URI"), span(0, 6, 10)))
            .collect()
    }
    let fixture = Fixture::new(false, cx).await;
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|_, _| async { Ok(json!(locations())) });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|_, _| async {
            Ok(Some(lsp::GotoDefinitionResponse::Array(locations())))
        });
    let trace = fixture.trace(6, cx).await.expect("trace");
    assert!(trace.gaps().contains(&TraceGap::Limit));
    cx.read(|cx| {
        assert!(
            trace
                .origins(&fixture.project, cx)
                .expect("current")
                .is_empty()
        )
    });
}

#[gpui::test]
async fn semantic_timeout_preserves_checked_results_only(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|_, _| async {
            Ok(json!({"uri":uri("lib.rs"),"range":span(0,6,10)}))
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|_, _| std::future::pending());
    let pending = fixture.trace(6, cx);
    cx.run_until_parked();
    cx.executor().advance_clock(LIMIT + Duration::from_secs(1));
    let trace = pending.await.expect("partial trace");
    assert!(trace.gaps().contains(&TraceGap::Timeout));
    cx.read(|cx| {
        assert_eq!(
            trace.origins(&fixture.project, cx).expect("current").len(),
            1
        )
    });
}

struct ProviderProbe(Arc<AtomicUsize>);
impl SymbolOriginProvider for ProviderProbe {
    fn origins(&self, input: &SymbolSnapshot) -> Result<Vec<SymbolContribution>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            SymbolContribution {
                path: input.path.clone(),
                version: input.version.clone(),
                range: span(0, 6, 10),
            },
            SymbolContribution {
                path: input.path.clone(),
                version: input.version.clone(),
                range: span(0, 6, 999),
            },
            SymbolContribution {
                path: input.path.clone(),
                version: clock::Global::new(),
                range: span(1, 7, 11),
            },
        ])
    }
}

#[gpui::test]
async fn semantic_provider_withdrawal_prevents_queued_callbacks(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let register = |cx: &mut TestAppContext| {
        fixture.project.update(cx, |project, cx| {
            project.register_symbol_origin_provider(
                "Rust".into(),
                Arc::new(ProviderProbe(calls.clone())),
                cx,
            )
        })
    };
    let registration = register(cx);
    let pending = fixture.trace(6, cx);
    drop(registration);
    assert!(pending.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let registration = register(cx);
    let result = fixture.trace(6, cx).await.expect("query");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.read(|cx| {
        let origins = result.origins(&fixture.project, cx).expect("current");
        assert_eq!(origins.len(), 1);
        assert!(
            origins
                .first()
                .expect("provider")
                .kinds
                .contains(&OriginKind::Contribution)
        );
        assert!(result.gaps().contains(&TraceGap::Filtered));
    });
    drop(registration);
    assert!(!cx.read(|cx| result.current(&fixture.project, cx)));
}

#[gpui::test]
async fn semantic_late_source_reply_is_not_published(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let source = fixture.source.clone();
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |_, mut cx| {
            let source = source.clone();
            async move {
                source.update(&mut cx, |buffer, cx| {
                    buffer.edit([(0..0, "// changed\n")], None, cx)
                });
                Ok(json!({"uri":uri("lib.rs"),"range":span(0,6,10)}))
            }
        });
    assert!(fixture.trace(6, cx).await.is_err());
}

#[gpui::test]
async fn semantic_revocation_before_dispatch_never_exposes_source(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let _registration = fixture.project.update(cx, |project, cx| {
        project.register_symbol_origin_provider(
            "Rust".into(),
            Arc::new(ProviderProbe(calls.clone())),
            cx,
        )
    });
    let pending = fixture.trace(6, cx);
    cx.update(|cx| {
        let project = fixture.project.read(cx);
        let store = project.worktree_store().downgrade();
        let tree = project
            .visible_worktrees(cx)
            .next()
            .expect("tree")
            .read(cx)
            .id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx);
            });
    });
    assert!(pending.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[gpui::test]
async fn semantic_legacy_remote_anchor_locations_need_an_independent_version(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(false, cx).await;
    let store = fixture
        .project
        .read_with(cx, |project, _| project.lsp_store());
    store.update(cx, |store, cx| {
        let id = *store
            .relevant_server_ids_for_capability_check(&fixture.source, cx)
            .iter()
            .next()
            .expect("language server");
        store.insert_synced_server_capabilities(
            id,
            r#"{"definitionProvider":true,"lumaSymbolOriginsV1":19}"#,
        );
        assert_eq!(peer::negotiated(store, &fixture.source, cx), Some((id, 19)));
        store.insert_synced_server_capabilities(id, r#"{"definitionProvider":true}"#);
        assert_eq!(peer::negotiated(store, &fixture.source, cx), None);
    });
}

#[gpui::test]
async fn semantic_transient_worktree_changes_cancel_queued_callbacks(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let _registration = fixture.project.update(cx, |project, cx| {
        project.register_symbol_origin_provider(
            "Rust".into(),
            Arc::new(ProviderProbe(calls.clone())),
            cx,
        )
    });
    let pending = fixture.trace(6, cx);
    fixture.project.update(cx, |_, cx| {
        let transient = crate::WorktreeId::from_usize(99);
        cx.emit(Event::WorktreeAdded(transient));
        cx.emit(Event::WorktreeRemoved(transient));
    });
    assert!(pending.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[gpui::test]
async fn semantic_remote_host_does_not_inspect_another_peers_document(cx: &mut TestAppContext) {
    use client::proto::{PeerId, REMOTE_SERVER_PEER_ID};
    let fixture = Fixture::new(false, cx).await;
    let store = fixture
        .project
        .read_with(cx, |project, _| project.buffer_store().clone());
    let other = PeerId {
        owner_id: 42,
        id: 7,
    };
    for peer in [other, REMOTE_SERVER_PEER_ID] {
        store
            .update(cx, |store, cx| {
                store.create_buffer_for_peer(&fixture.source, peer, cx)
            })
            .await
            .expect("share with one peer");
        cx.read(|cx| {
            let project = fixture.project.read(cx);
            let source = fixture.source.read(cx);
            assert!(store.read(cx).is_shared(source.remote_id(), cx));
            let path = ProjectPath::from_file(source.file().expect("source").as_ref(), cx);
            let claim = peer::document(source, &path);
            assert_eq!(
                peer::inspect(project.lsp_store().read(cx), &claim, cx).is_some(),
                peer == REMOTE_SERVER_PEER_ID
            );
        });
    }
}

const QUOTE: &str = "fn quote(count: i32, other: i32) -> i32 { let cost = calc::price(count); let extra = calc::price(other); cost }";
const PRICE: &str = "pub fn price(amount: i32) -> i32 { crate::math::scale(amount) }";
const SCALE: &str = "pub fn scale(rate: i32) -> i32 { rate * 2 }";

fn direct_calls(fixture: &Fixture) {
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|params, _| async move {
            let from = params["textDocument"]["uri"].as_str().expect("file");
            if from.ends_with("/lib.rs") {
                Ok(json!({"uri":uri("calc.rs"),"range":span(0,7,12)}))
            } else if from.ends_with("/calc.rs") {
                Ok(json!({"uri":uri("math.rs"),"range":span(0,7,12)}))
            } else {
                Ok(Value::Null)
            }
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|params, _| async move {
            let from = params.text_document_position.text_document.uri;
            let (file, source, name) = if from.as_str().ends_with("/calc.rs") {
                ("lib.rs", QUOTE, "price")
            } else if from.as_str().ends_with("/math.rs") {
                ("calc.rs", PRICE, "scale")
            } else {
                return Ok(Some(Vec::new()));
            };
            Ok(Some(
                source
                    .match_indices(name)
                    .map(|(start, _)| {
                        lsp::Location::new(
                            uri(file).parse().expect("local URI"),
                            span(0, start as u32, (start + name.len()) as u32),
                        )
                    })
                    .collect(),
            ))
        });
}

const DYNAMIC_CALLS: &str = "fn calculate(rate: &dyn Price, amount: i32, other: i32) -> i32 { let value = rate.scale(amount); let unused = rate.scale(other); value }";
const PRICE_TRAIT: &str = "pub trait Price { fn scale(&self, input: i32) -> i32; }";
const DOUBLE: &str =
    "struct Double; impl Price for Double { fn scale(&self, input: i32) -> i32 { input * 2 } }";
const SINGLE: &str =
    "struct Single; impl Price for Single { fn scale(&self, input: i32) -> i32 { input } }";

fn price_location(path: &str, source: &str) -> lsp::Location {
    let offset = source.find("scale").expect("scale") as u32;
    lsp::Location::new(uri(path).parse().expect("URI"), span(0, offset, offset + 5))
}

async fn dispatch_fixture(cx: &mut TestAppContext) -> Fixture {
    let fixture = Fixture::with_files(
        false,
        true,
        &[
            ("lib.rs", DYNAMIC_CALLS),
            ("price.rs", PRICE_TRAIT),
            ("double.rs", DOUBLE),
            ("single.rs", SINGLE),
        ],
        cx,
    )
    .await;
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|params, _| async move {
            assert_eq!(params["textDocument"]["uri"], uri("lib.rs"));
            Ok(json!(price_location("price.rs", PRICE_TRAIT)))
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|params, _| async move {
            let position = params.text_document_position_params;
            let expected = price_location("price.rs", PRICE_TRAIT);
            assert_eq!(position.text_document.uri, expected.uri);
            assert_eq!(position.position, expected.range.start);
            Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                price_location("double.rs", DOUBLE),
                price_location("single.rs", SINGLE),
                price_location("double.rs", DOUBLE),
            ])))
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|params, _| async move {
            Ok(Some(
                if params
                    .text_document_position
                    .text_document
                    .uri
                    .as_str()
                    .ends_with("/double.rs")
                {
                    vec![price_location("lib.rs", DYNAMIC_CALLS)]
                } else {
                    Vec::new()
                },
            ))
        });
    fixture
}

#[gpui::test]
async fn value_flow_dispatch_keeps_alternatives_and_rechecks_inverse(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let fixture = dispatch_fixture(cx).await;
    let result = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(DYNAMIC_CALLS.rfind("value").expect("selected")),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("dispatch from use");
    let leaf = cx.read(|cx| {
        let (trace, buffers) = result.checked(&fixture.project, cx).expect("current");
        assert_eq!(buffers.len(), 4, "{trace:?}");
        let parameters = trace
            .steps
            .iter()
            .filter(|s| s.dispatch.is_some() && s.kind == Kind::Parameter && s.document != 0)
            .collect::<Vec<_>>();
        assert_eq!(parameters.len(), 2, "{trace:?}");
        for step in &parameters {
            let path = step.dispatch.as_ref().expect("candidate");
            assert!(step.is_possible());
            assert!(
                !step.conditional,
                "unconditional code with multiple runtime targets"
            );
            let owners = step.dispatch_owners.as_ref().expect("dispatch owners");
            assert_eq!(PRICE_TRAIT.get(owners.declaration.clone()), Some("Price"));
            let text = buffers
                .get(step.document)
                .expect("implementation")
                .read(cx)
                .text();
            assert!(matches!(
                text.get(owners.implementation.clone()),
                Some("Double" | "Single")
            ));
            assert_eq!(path.definition.caller, 0);
            assert_eq!(path.definition.callee, 1);
            assert_eq!(
                path.definition.reference.start,
                DYNAMIC_CALLS.find("scale").expect("first")
            );
            assert_eq!(path.implementation, step.document);
        }
        assert!(trace.steps.iter().any(|s| s.document == 0
            && s.kind == Kind::Parameter
            && DYNAMIC_CALLS.get(s.range.clone()) == Some("amount")));
        assert!(
            !trace
                .steps
                .iter()
                .any(|s| s.document == 0 && DYNAMIC_CALLS.get(s.range.clone()) == Some("other"))
        );
        buffers
            .iter()
            .find(|buffer| buffer.read(cx).text() == DOUBLE)
            .expect("double")
            .clone()
    });
    let inverse = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                leaf.clone(),
                leaf.read(cx)
                    .anchor_after(DOUBLE.find("input").expect("parameter")),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("inverse");
    cx.read(|cx| {
        let (trace, buffers) = inverse.checked(&fixture.project, cx).expect("current");
        assert!(
            trace
                .steps
                .iter()
                .any(|step| buffers.get(step.document) == Some(&fixture.source)
                    && step.is_possible()
                    && step.dispatch.is_some()
                    && step.dispatch_owners.is_some()
                    && DYNAMIC_CALLS.get(step.range.clone()) == Some("amount")),
            "{trace:?}"
        );
        assert!(
            !buffers
                .iter()
                .any(|buffer| buffer.read(cx).text() == SINGLE)
        );
    });
    leaf.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edited\n")], None, cx)
    });
    cx.read(|cx| {
        assert!(!result.current(&fixture.project, cx));
        assert!(!inverse.current(&fixture.project, cx));
    });
}

#[gpui::test]
async fn value_flow_dispatch_reuses_declaration_without_collapsing_calls(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let fixture = dispatch_fixture(cx).await;
    let both = "fn calculate(rate: &dyn Price, amount: i32) -> i32 { rate.scale(amount) + rate.scale(amount) }";
    fixture.source.update(cx, |buffer, cx| {
        buffer.edit([(0..buffer.len(), both)], None, cx);
    });
    let count = Arc::new(AtomicUsize::new(0));
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>({
            let count = count.clone();
            move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(Some(lsp::GotoDefinitionResponse::Scalar(price_location(
                        "double.rs",
                        DOUBLE,
                    ))))
                }
            }
        });
    cx.run_until_parked();
    let result = fixture
        .project
        .update(cx, |owner, cx| {
            let anchor = fixture
                .source
                .read(cx)
                .anchor_after(both.find("amount").expect("input"));
            owner.trace_values(fixture.source.clone(), anchor, Direction::Sinks, cx)
        })
        .await
        .expect("trace two calls");
    cx.read(|cx| {
        let (trace, _) = result.checked(&fixture.project, cx).expect("live");
        let starts = trace
            .steps
            .iter()
            .filter(|item| item.kind == Kind::Parameter && item.document != 0)
            .map(|item| {
                assert!(item.is_possible());
                assert!(!item.conditional);
                assert!(item.dispatch_owners.is_some());
                item.dispatch
                    .as_ref()
                    .expect("possible target")
                    .definition
                    .reference
                    .start
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            starts,
            both.match_indices("scale")
                .map(|(index, _)| index)
                .collect(),
            "{trace:?}"
        );
    });
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[gpui::test]
async fn value_flow_immediate_requery_keeps_temporary_documents_resolvable(
    cx: &mut TestAppContext,
) {
    use language::value_flow::{Direction, Kind};

    let fixture = dispatch_fixture(cx).await;
    // Starting the next query without pumping the dispatcher exercises the
    // interval in which the previous result has dropped but its didClose is queued.
    for (needle, direction) in [
        ("value }", Direction::Sources),
        ("amount:", Direction::Sinks),
        ("value }", Direction::Sources),
    ] {
        let trace = fixture
            .project
            .update(cx, |owner, cx| {
                let offset = DYNAMIC_CALLS.find(needle).expect("selector");
                owner.trace_values(
                    fixture.source.clone(),
                    fixture.source.read(cx).anchor_after(offset),
                    direction,
                    cx,
                )
            })
            .await
            .expect("trace");
        cx.read(|cx| {
            let (flow, docs) = trace.checked(&fixture.project, cx).expect("live");
            let sources = flow
                .steps
                .iter()
                .filter(|step| {
                    step.kind == Kind::Parameter && step.dispatch.is_some() && step.document != 0
                })
                .map(|step| step.document)
                .collect::<BTreeSet<_>>();
            assert_eq!(
                sources.len(),
                2,
                "{needle}: {} documents, {flow:?}",
                docs.len()
            );
        });
    }
}

const NARROW_CALL: &str = "import { Narrow } from './narrow'; export function test(s: Narrow, amount: number) { const total = s.apply(amount); return total; }";
const STEP_DECL: &str = "export interface Step { apply(x: number): number; }";
const NARROW_DECL: &str =
    "import { Step } from './step'; export interface Narrow extends Step { tag: number; }";
const BASE_DECL: &str = "import { Narrow } from './narrow'; export abstract class Base implements Narrow { tag = 1; abstract apply(x: number): number; }";
const LEAF_DECL: &str = "import { Base } from './base'; export class Leaf extends Base { apply(x: number): number { return x + 1; } }";
const PEER_DECL: &str = "import { Step } from './step'; export class Peer implements Step { apply(x: number): number { return x - 1; } }";

#[derive(Clone, Copy)]
enum ParentAnswer {
    Unique,
    Ambiguous,
    Excluded,
}

const NARROW_DIRECT: &str = "import { Narrow } from './narrow'; export class Direct implements Narrow { tag = 2; apply(x: number): number { return x; } }";

async fn narrow_dispatch(answer: ParentAnswer, cx: &mut TestAppContext) -> Fixture {
    narrow_dispatch_with_gate(answer, None, cx).await
}

async fn narrow_dispatch_with_gate(
    answer: ParentAnswer,
    gate: Option<async_channel::Receiver<()>>,
    cx: &mut TestAppContext,
) -> Fixture {
    let fixture = Fixture::with_files(
        true,
        true,
        &[
            ("app.ts", NARROW_CALL),
            ("step.ts", STEP_DECL),
            ("narrow.ts", NARROW_DECL),
            ("base.ts", BASE_DECL),
            ("omitted-package/base.ts", BASE_DECL),
            ("leaf.ts", LEAF_DECL),
            ("direct.ts", NARROW_DIRECT),
            ("peer.ts", PEER_DECL),
        ],
        cx,
    )
    .await;
    let routes = [
        ("app.ts", NARROW_CALL, "apply", "step.ts", STEP_DECL),
        ("app.ts", NARROW_CALL, "Narrow", "narrow.ts", NARROW_DECL),
        ("narrow.ts", NARROW_DECL, "Step", "step.ts", STEP_DECL),
        ("base.ts", BASE_DECL, "Narrow", "narrow.ts", NARROW_DECL),
        ("leaf.ts", LEAF_DECL, "Base", "base.ts", BASE_DECL),
        (
            "direct.ts",
            NARROW_DIRECT,
            "Narrow",
            "narrow.ts",
            NARROW_DECL,
        ),
        ("peer.ts", PEER_DECL, "Step", "step.ts", STEP_DECL),
    ];
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |params, _| {
            let gate = gate.clone();
            async move {
                for (file, text, name, target, source) in routes {
                    let origin = function_location(file, text, name);
                    if params["textDocument"]["uri"] == origin.uri.as_str()
                        && params["position"] == json!(origin.range.start)
                    {
                        if file == "base.ts"
                            && let Some(gate) = &gate
                        {
                            gate.recv().await.expect("resume parent definition");
                        }
                        let location = function_location(target, source, name);
                        if file == "leaf.ts" {
                            let excluded =
                                function_location("omitted-package/base.ts", BASE_DECL, "Base");
                            match answer {
                                ParentAnswer::Unique => {}
                                ParentAnswer::Ambiguous => return Ok(json!([location, excluded])),
                                ParentAnswer::Excluded => return Ok(json!(excluded)),
                            }
                        }
                        return Ok(json!(location));
                    }
                }
                Ok(Value::Null)
            }
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|_, _| async move {
            Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                function_location("peer.ts", PEER_DECL, "apply"),
                function_location("leaf.ts", LEAF_DECL, "apply"),
                function_location("leaf.ts", LEAF_DECL, "apply"),
            ])))
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|params, _| async move {
            let origin = params.text_document_position;
            let implementations = [
                function_location("leaf.ts", LEAF_DECL, "apply"),
                function_location("direct.ts", NARROW_DIRECT, "apply"),
            ];
            Ok(Some(
                if implementations.iter().any(|implementation| {
                    origin.text_document.uri == implementation.uri
                        && origin.position == implementation.range.start
                }) {
                    vec![function_location("app.ts", NARROW_CALL, "apply")]
                } else {
                    Vec::new()
                },
            ))
        });
    fixture
}

#[gpui::test]
async fn value_flow_uses_a_narrow_receiver_and_tracks_intermediate_types(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let fixture = narrow_dispatch(ParentAnswer::Unique, cx).await;
    let trace = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(NARROW_CALL.find("amount").expect("parameter")),
                Direction::Sinks,
                cx,
            )
        })
        .await
        .expect("forward");
    let (leaf, base) = cx.read(|cx| {
        let (flow, documents) = trace.checked(&fixture.project, cx).expect("current");
        let branches = flow
            .steps
            .iter()
            .filter(|step| {
                step.document != 0 && step.kind == Kind::Parameter && step.dispatch.is_some()
            })
            .collect::<Vec<_>>();
        assert_eq!(branches.len(), 1, "{flow:?}");
        let step = branches.first().expect("implementation");
        let leaf = documents.get(step.document).expect("file").clone();
        assert_eq!(leaf.read(cx).text(), LEAF_DECL);
        assert_eq!(LEAF_DECL.get(step.range.clone()), Some("x"));
        assert!(
            flow.steps
                .iter()
                .all(|step| documents.get(step.document).is_some_and(|doc| {
                    let text = doc.read(cx).text();
                    text != BASE_DECL && text != PEER_DECL && text != NARROW_DECL
                }))
        );
        let base = documents
            .iter()
            .find(|doc| doc.read(cx).text() == BASE_DECL)
            .expect("intermediate proof");
        (leaf, base.clone())
    });
    let inverse = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                leaf.clone(),
                leaf.read(cx)
                    .anchor_after(LEAF_DECL.find("x: number").expect("parameter")),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("inverse");
    cx.read(|cx| {
        let (flow, docs) = inverse.checked(&fixture.project, cx).expect("current");
        assert!(
            flow.steps
                .iter()
                .any(|step| docs.get(step.document) == Some(&fixture.source)
                    && step.kind == Kind::Parameter
                    && NARROW_CALL.get(step.range.clone()) == Some("amount")),
            "{flow:?}"
        );
        assert!(!docs.iter().any(|doc| doc.read(cx).text() == PEER_DECL));
    });
    base.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// changed\n")], None, cx)
    });
    cx.read(|cx| {
        assert!(!trace.current(&fixture.project, cx));
        assert!(!inverse.current(&fixture.project, cx));
    });
}

#[gpui::test]
async fn value_flow_rejects_ambiguous_intermediate_types_before_filtering(cx: &mut TestAppContext) {
    assert_inaccessible_parent(ParentAnswer::Ambiguous, cx).await;
}

#[gpui::test]
async fn value_flow_never_opens_an_excluded_parent_to_complete_a_dispatch(cx: &mut TestAppContext) {
    assert_inaccessible_parent(ParentAnswer::Excluded, cx).await;
}

async fn assert_inaccessible_parent(answer: ParentAnswer, cx: &mut TestAppContext) {
    use language::value_flow::{Direction, IncompleteReason};
    let reason = match answer {
        ParentAnswer::Ambiguous => IncompleteReason::AmbiguousDefinition,
        ParentAnswer::Excluded => IncompleteReason::InaccessibleDeclaration,
        ParentAnswer::Unique => unreachable!("a unique parent is accessible"),
    };
    let fixture = narrow_dispatch(answer, cx).await;
    let trace = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(NARROW_CALL.find("amount").expect("parameter")),
                Direction::Sinks,
                cx,
            )
        })
        .await
        .expect("partial");
    cx.read(|cx| {
        let (flow, docs) = trace.checked(&fixture.project, cx).expect("current");
        assert!(flow.incomplete);
        assert!(flow.reasons().contains(&reason), "{flow:?}");
        assert!(!flow.steps.iter().any(|step| step.dispatch.is_some()));
        assert!(!docs.iter().any(|doc| doc.read(cx).text() == BASE_DECL));
        assert!(
            !fixture
                .project
                .read(cx)
                .opened_buffers(cx)
                .into_iter()
                .any(|doc| doc.read(cx).text() == BASE_DECL)
        );
    });
    assert_narrow_alternatives(&fixture, Some(reason), cx).await;
}

#[gpui::test]
async fn value_flow_dispatch_keeps_both_visible_narrow_paths(cx: &mut TestAppContext) {
    let fixture = narrow_dispatch(ParentAnswer::Unique, cx).await;
    assert_narrow_alternatives(&fixture, None, cx).await;
}

async fn assert_narrow_alternatives(
    fixture: &Fixture,
    leaf_failure: Option<language::value_flow::IncompleteReason>,
    cx: &mut TestAppContext,
) {
    use language::value_flow::{Direction, Kind};
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|_, _| async move {
            Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                function_location("leaf.ts", LEAF_DECL, "apply"),
                function_location("direct.ts", NARROW_DIRECT, "apply"),
            ])))
        });
    let trace = fixture
        .project
        .update(cx, |owner, cx| {
            let offset = NARROW_CALL.find("amount:").expect("parameter");
            let anchor = fixture.source.read(cx).anchor_after(offset);
            owner.trace_values(fixture.source.clone(), anchor, Direction::Sinks, cx)
        })
        .await
        .expect("narrow forward");
    let implementations = cx.read(|cx| {
        let (flow, docs) = trace.checked(&fixture.project, cx).expect("current");
        if let Some(reason) = leaf_failure {
            assert!(
                flow.incomplete && flow.reasons().contains(&reason),
                "{flow:?}"
            );
            assert!(!docs.iter().any(|doc| doc.read(cx).text() == BASE_DECL));
        }
        let branches = flow
            .steps
            .iter()
            .filter(|step| step.kind == Kind::Parameter && step.dispatch.is_some())
            .collect::<Vec<_>>();
        assert_eq!(
            branches.len(),
            1 + usize::from(leaf_failure.is_none()),
            "{flow:?}"
        );
        [(LEAF_DECL, leaf_failure), (NARROW_DIRECT, None)].map(|(source, failure)| {
            let implementation = docs
                .iter()
                .find(|doc| doc.read(cx).text() == source)
                .expect("candidate method");
            let parameter = source.find("x: number").expect("implementation parameter");
            let matched = branches.iter().filter(|step| {
                docs.get(step.document) == Some(implementation)
                    && step.range == (parameter..parameter + 1)
                    && step.is_possible()
            });
            assert_eq!(matched.count(), usize::from(failure.is_none()), "{flow:?}");
            (implementation.clone(), parameter, failure)
        })
    });
    for (implementation, parameter, failure) in implementations {
        let reverse = fixture
            .project
            .update(cx, |owner, cx| {
                let anchor = implementation.read(cx).anchor_after(parameter);
                owner.trace_values(implementation.clone(), anchor, Direction::Sources, cx)
            })
            .await
            .expect("narrow reverse");
        cx.read(|cx| {
            let (flow, docs) = reverse.checked(&fixture.project, cx).expect("current");
            if let Some(reason) = failure {
                assert!(
                    flow.incomplete && flow.reasons().contains(&reason),
                    "{flow:?}"
                );
                assert!(
                    flow.steps.iter().all(|step| step.dispatch.is_none()),
                    "{flow:?}"
                );
            }
            let callers = flow.steps.iter().filter(|step| {
                docs.get(step.document) == Some(&fixture.source)
                    && step.kind == Kind::Parameter
                    && step.dispatch.is_some()
                    && NARROW_CALL.get(step.range.clone()) == Some("amount")
            });
            assert_eq!(callers.count(), usize::from(failure.is_none()), "{flow:?}");
            if leaf_failure.is_some() {
                assert!(!docs.iter().any(|doc| doc.read(cx).text() == BASE_DECL));
                assert!(
                    !fixture
                        .project
                        .read(cx)
                        .opened_buffers(cx)
                        .into_iter()
                        .any(|doc| doc.read(cx).text() == BASE_DECL)
                );
            }
        });
    }
}

#[gpui::test]
async fn value_flow_specializes_shared_generic_declarations_per_receiver(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};

    const CALLS: &str = "import { Step } from './step'; export function test(a: Step<number>, b: Step<string>, price: number, name: string) { const left = a.apply(price); const right = b.apply(name); return left + right; }";
    const STEP: &str = "export interface Step<T> { apply(item: T): T; }";
    const PRICE: &str = "import { Step } from './step'; export class Price implements Step<number> { apply(item: number): number { return item + 1; } }";
    const NAME: &str = "import { Step } from './step'; export class Name implements Step<string> { apply(item: string): string { return item; } }";
    const INVALID: &str = "import { Step } from './step'; export class Invalid implements Step<number> { apply(item: number): string { return 'wrong'; } }";
    let fixture = Fixture::with_files(
        true,
        true,
        &[
            ("app.ts", CALLS),
            ("step.ts", STEP),
            ("price.ts", PRICE),
            ("name.ts", NAME),
            ("invalid.ts", INVALID),
        ],
        cx,
    )
    .await;
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|params, _| async move {
            let file = params["textDocument"]["uri"]
                .as_str()
                .expect("request document");
            for (path, source) in [
                ("app.ts", CALLS),
                ("price.ts", PRICE),
                ("name.ts", NAME),
                ("invalid.ts", INVALID),
            ] {
                if file != uri(path) {
                    continue;
                }
                let at = params["position"]["character"]
                    .as_u64()
                    .expect("type reference") as usize;
                let suffix = source.get(at..).expect("valid position");
                if suffix.starts_with("apply(") {
                    return Ok(json!(function_location("step.ts", STEP, "apply")));
                }
                if suffix.starts_with("Step<") {
                    return Ok(json!(function_location("step.ts", STEP, "Step")));
                }
            }
            Ok(Value::Null)
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(|_, _| async {
            Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                function_location("invalid.ts", INVALID, "apply"),
                function_location("name.ts", NAME, "apply"),
                function_location("price.ts", PRICE, "apply"),
            ])))
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|_, _| async {
            Ok(Some(
                CALLS
                    .match_indices("apply(")
                    .map(|(at, _)| {
                        lsp::Location::new(
                            uri("app.ts").parse().expect("call URI"),
                            span(0, at as u32, at as u32 + 5),
                        )
                    })
                    .collect(),
            ))
        });
    for (variable, call, valid) in [
        ("price", "apply(price)", PRICE),
        ("name", "apply(name)", NAME),
    ] {
        let forward = fixture
            .project
            .update(cx, |project, cx| {
                project.trace_values(
                    fixture.source.clone(),
                    fixture
                        .source
                        .read(cx)
                        .anchor_after(CALLS.find(variable).expect("parameter")),
                    Direction::Sinks,
                    cx,
                )
            })
            .await
            .expect("generic dispatch");
        let target = cx.read(|cx| {
            let (flow, documents) = forward.checked(&fixture.project, cx).expect("current");
            let mut matches = flow
                .steps
                .iter()
                .filter(|step| step.kind == Kind::Parameter && step.document != 0);
            let first = matches
                .next()
                .unwrap_or_else(|| panic!("no compatible implementation for {variable}: {flow:?}"));
            assert!(
                matches.next().is_none(),
                "unrelated specialization {flow:?}"
            );
            let branch = first.dispatch.as_ref().expect("dynamic branch");
            assert_eq!(
                branch.definition.reference.start,
                CALLS.find(call).expect("selector")
            );
            let target = documents.get(first.document).expect("body").clone();
            assert_eq!(target.read(cx).text(), valid);
            target
        });
        let reverse = fixture
            .project
            .update(cx, |project, cx| {
                project.trace_values(
                    target.clone(),
                    target
                        .read(cx)
                        .anchor_after(valid.find("item:").expect("parameter")),
                    Direction::Sources,
                    cx,
                )
            })
            .await
            .expect("reverse specialization");
        cx.read(|cx| {
            let (flow, documents) = reverse.checked(&fixture.project, cx).expect("current");
            let inputs = flow
                .steps
                .iter()
                .filter(|step| {
                    step.kind == Kind::Parameter
                        && documents.get(step.document) == Some(&fixture.source)
                })
                .map(|step| CALLS.get(step.range.clone()).expect("exact input"))
                .collect::<Vec<_>>();
            assert_eq!(inputs, vec![variable], "{flow:?}");
        });
    }
}

#[gpui::test]
async fn value_flow_typescript_repeated_dispatch_preserves_each_argument(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let source = "import { Step } from './step'; export function test(s: Step, a: number, b: number) { const left = s.apply(a); const right = s.apply(b); return left + right; }";
    let base = "export interface Step { apply(x: number): number; }";
    let add = "import { Step } from './step'; export class Add implements Step { apply(x: number): number { return x + 1; } }";
    let double = "import { Step } from './step'; export class Double implements Step { apply(x: number): number { return x * 2; } }";
    let fixture = Fixture::at(
        true,
        true,
        &[
            ("dynamic.ts", source),
            ("step.ts", base),
            ("add.ts", add),
            ("double.ts", double),
        ],
        "dynamic.ts",
        false,
        cx,
    )
    .await;
    let declaration = function_location("step.ts", base, "apply");
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |params, _| {
            let at_call = params["position"]["character"]
                .as_u64()
                .is_some_and(|offset| {
                    source
                        .match_indices("apply")
                        .any(|(i, _)| i as u64 == offset)
                });
            let target = if at_call {
                json!(declaration)
            } else {
                Value::Null
            };
            async move { Ok(target) }
        });
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(move |_, _| async move {
            Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                function_location("add.ts", add, "apply"),
                function_location("double.ts", double, "apply"),
                function_location("add.ts", add, "apply"),
            ])))
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(|_, _| async { Ok(Some(Vec::new())) });
    for (input, direction, call, other) in [
        ("left +", Direction::Sources, "apply(a)", "b"),
        ("right;", Direction::Sources, "apply(b)", "a"),
        ("a: number", Direction::Sinks, "apply(a)", "b"),
        ("b: number", Direction::Sinks, "apply(b)", "a"),
    ] {
        let trace = fixture
            .project
            .update(cx, |owner, cx| {
                let offset = source.find(input).expect("selection");
                owner.trace_values(
                    fixture.source.clone(),
                    fixture.source.read(cx).anchor_after(offset),
                    direction,
                    cx,
                )
            })
            .await
            .expect("trace");
        cx.read(|cx| {
            let (flow, docs) = trace.checked(&fixture.project, cx).expect("live");
            let mut owners = BTreeSet::new();
            for step in flow
                .steps
                .iter()
                .filter(|step| step.document != 0 && step.kind == Kind::Parameter)
            {
                let dispatch = step.dispatch.as_ref().expect("possible target");
                assert_eq!(
                    dispatch.definition.reference.start,
                    source.find(call).expect("call site")
                );
                let range = step
                    .dispatch_owners
                    .as_ref()
                    .expect("owner")
                    .implementation
                    .clone();
                let text = docs.get(step.document).expect("document").read(cx).text();
                assert!(owners.insert(text.get(range).expect("type name").to_owned()));
            }
            assert_eq!(
                owners,
                BTreeSet::from(["Add".to_owned(), "Double".to_owned()]),
                "{input}"
            );
            assert!(!flow.steps.iter().any(|step| step.document == 0
                && step.kind == Kind::Parameter
                && source.get(step.range.clone()) == Some(other)));
        });
    }
}

#[gpui::test]
async fn value_flow_releases_analysis_documents_while_stale_result_is_retained(
    cx: &mut TestAppContext,
) {
    let fixture = dispatch_fixture(cx).await;
    let result = fixture
        .project
        .update(cx, |owner, cx| {
            let anchor = fixture
                .source
                .read(cx)
                .anchor_after(DYNAMIC_CALLS.rfind("value").expect("use"));
            owner.trace_values(
                fixture.source.clone(),
                anchor,
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("live trace");
    let target = cx.read(|cx| {
        result
            .checked(&fixture.project, cx)
            .expect("live")
            .1
            .get(1)
            .expect("unopened declaration")
            .clone()
    });
    let registered = |buffer: &Entity<Buffer>, cx: &App| {
        fixture
            .project
            .read(cx)
            .lsp_store()
            .read(cx)
            .current_document_version(buffer.read(cx), fixture.server.server.server_id())
            .is_some()
    };
    assert!(cx.read(|cx| registered(&target, cx)));
    fixture.source.update(cx, |source, cx| {
        source.edit([(0..0, "// changed\n")], None, cx)
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(!result.current(&fixture.project, cx));
        assert!(
            !registered(&target, cx),
            "expired trace leaked a language-server document"
        );
        assert!(
            registered(&fixture.source, cx),
            "lost the editor's own registration"
        );
    });
}

#[gpui::test]
async fn value_flow_dispatch_requires_unique_declaration_and_visible_implementations(
    cx: &mut TestAppContext,
) {
    use language::value_flow::Direction;
    let fixture = dispatch_fixture(cx).await;
    for ambiguous in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        if ambiguous {
            fixture
                .server
                .set_request_handler::<RawDefinition, _, _>(|_, _| async {
                    Ok(json!([
                        price_location("price.rs", PRICE_TRAIT),
                        price_location("hidden.rs", PRICE_TRAIT)
                    ]))
                });
        }
        fixture
            .server
            .set_request_handler::<request::GotoImplementation, _, _>({
                let calls = calls.clone();
                move |_, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async {
                        Ok(Some(lsp::GotoDefinitionResponse::Array(vec![
                            price_location("hidden.rs", DOUBLE),
                        ])))
                    }
                }
            });
        let result = fixture
            .project
            .update(cx, |project, cx| {
                project.trace_values(
                    fixture.source.clone(),
                    fixture
                        .source
                        .read(cx)
                        .anchor_after(DYNAMIC_CALLS.rfind("value").expect("selected")),
                    Direction::Sources,
                    cx,
                )
            })
            .await
            .expect("partial");
        cx.read(|cx| {
            let (trace, buffers) = result.checked(&fixture.project, cx).expect("current");
            assert!(trace.incomplete);
            assert!(trace.steps.iter().all(|step| step.dispatch.is_none()));
            assert_eq!(buffers.len(), if ambiguous { 1 } else { 2 });
        });
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!ambiguous));
    }
}

#[gpui::test]
async fn value_flow_opens_two_synchronized_files_and_invalidates_the_chain(
    cx: &mut TestAppContext,
) {
    use language::value_flow::{Direction, Kind};
    let fixture = Fixture::setup(false, true, cx).await;
    direct_calls(&fixture);
    let trace = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(QUOTE.rfind("cost").expect("cost")),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("sources");
    let leaf = cx.read(|cx| {
        let (flow, documents) = trace.checked(&fixture.project, cx).expect("current");
        assert_eq!(documents.len(), 3, "{flow:?}");
        assert!(flow.steps.iter().any(|s| s.document == 2
            && s.kind == Kind::Parameter
            && SCALE.get(s.range.clone()) == Some("rate")));
        assert!(flow.steps.iter().any(|s| s.document == 0
            && s.kind == Kind::Parameter
            && QUOTE.get(s.range.clone()) == Some("count")));
        assert!(
            !flow
                .steps
                .iter()
                .any(|s| s.document == 0 && QUOTE.get(s.range.clone()) == Some("other"))
        );
        documents.last().expect("leaf").clone()
    });
    let callers = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                leaf.clone(),
                leaf.read(cx)
                    .anchor_after(SCALE.find("rate").expect("rate")),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("incoming callers");
    cx.read(|cx| {
        let (flow, docs) = callers
            .checked(&fixture.project, cx)
            .expect("valid callers");
        for name in ["count", "other"] {
            assert!(
                flow.steps.iter().any(|s| s.kind == Kind::Parameter
                    && docs.get(s.document) == Some(&fixture.source)
                    && QUOTE.get(s.range.clone()) == Some(name)),
                "{flow:?}"
            );
        }
    });
    leaf.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// changed\n")], None, cx)
    });
    cx.read(|cx| {
        assert!(trace.checked(&fixture.project, cx).is_none());
        assert!(callers.checked(&fixture.project, cx).is_none());
    });
}

#[gpui::test]
async fn value_flow_rejects_ambiguous_definitions_before_path_filtering(cx: &mut TestAppContext) {
    let fixture = Fixture::setup(false, true, cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    fixture.server.set_request_handler::<RawDefinition, _, _>({
        let calls = calls.clone();
        move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Ok(json!([
                    {"uri":uri("calc.rs"),"range":span(0,7,12)},
                    {"uri":uri("hidden.rs"),"range":span(0,0,3)}
                ]))
            }
        }
    });
    let trace = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(QUOTE.rfind("cost").expect("cost")),
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("bounded trace");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.read(|cx| {
        let (flow, docs) = trace.checked(&fixture.project, cx).expect("valid");
        assert!(flow.incomplete);
        assert_eq!(docs.len(), 1);
        assert_eq!(fixture.project.read(cx).opened_buffers(cx).len(), 1);
    });
}

#[gpui::test]
async fn value_flow_revocation_stops_a_queued_lookup(cx: &mut TestAppContext) {
    let fixture = Fixture::setup(false, true, cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    fixture.server.set_request_handler::<RawDefinition, _, _>({
        let calls = calls.clone();
        move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(json!({"uri":uri("calc.rs"),"range":span(0,7,12)})) }
        }
    });
    let trace = fixture.project.update(cx, |project, cx| {
        project.trace_values(
            fixture.source.clone(),
            fixture
                .source
                .read(cx)
                .anchor_after(QUOTE.rfind("cost").expect("cost")),
            language::value_flow::Direction::Sources,
            cx,
        )
    });
    cx.update(|cx| {
        let owner = fixture.project.read(cx);
        let store = owner.worktree_store().downgrade();
        let tree = owner
            .visible_worktrees(cx)
            .next()
            .expect("tree")
            .read(cx)
            .id();
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx);
            });
    });
    assert!(trace.await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[gpui::test]
async fn value_flow_reverse_reference_requires_exact_definition(cx: &mut TestAppContext) {
    let fixture = Fixture::setup(false, true, cx).await;
    direct_calls(&fixture);
    let (price, _registration) = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(Path::new(path!("/trace")).join("calc.rs"), cx)
        })
        .await
        .expect("callee");
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(|_, _| async {
            Ok(json!({"uri":uri("math.rs"),"range":span(0,7,12)}))
        });
    cx.run_until_parked();
    let result = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                price.clone(),
                price
                    .read(cx)
                    .anchor_after(PRICE.find("amount").expect("amount")),
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("reference lookup");
    cx.read(|cx| {
        let (flow, _) = result.checked(&fixture.project, cx).expect("valid root");
        assert!(flow.incomplete);
        assert!(flow.steps.iter().all(|step| step.document == 0));
    });
}

const CARGO_USE: &str = "fn charge(amount:i32) -> i32 { let value = costs::total(amount); value }";
const CARGO_MATH: &str = "pub fn total(input:i32) -> i32 { input + 7 }";
const CARGO_ROOT: &str = "[workspace]\nmembers=['packages/*']\n[workspace.dependencies]\ncosts={package='price-math',path='packages/math'}\n";
const CARGO_APP: &str = "[package]\nname='app'\nversion='0.1.0'\n";
const CARGO_TARGET: &str = "packages/math/src/lib.rs";
const CARGO_CLIENT: &str = "packages/app/src/lib.rs";

fn function_location(path: &str, source: &str, name: &str) -> lsp::Location {
    let start = source.rfind(name).expect("identifier") as u32;
    lsp::Location::new(
        uri(path).parse().expect("URI"),
        span(0, start, start + name.len() as u32),
    )
}

fn mock_module_call(
    fixture: &Fixture,
    caller: &str,
    source: &str,
    reference: &str,
    target: &str,
    definition: &str,
    name: &str,
) {
    let call = function_location(caller, source, reference);
    let method = function_location(target, definition, name);
    mock_module_locations(fixture, call, method);
}

fn mock_module_locations(fixture: &Fixture, call: lsp::Location, method: lsp::Location) {
    fixture.server.set_request_handler::<RawDefinition, _, _>({
        let call = call.clone();
        let method = method.clone();
        move |params, _| {
            let at_call = params["position"] == json!(call.range.start)
                && params["textDocument"]["uri"] == call.uri.as_str();
            let target = if at_call { json!(method) } else { Value::Null };
            async move { Ok(target) }
        }
    });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(move |params, _| {
            let position = params.text_document_position;
            let rows = if position.text_document.uri == method.uri
                && position.position == method.range.start
            {
                vec![call.clone()]
            } else {
                Vec::new()
            };
            async move { Ok(Some(rows)) }
        });
}

async fn module_sources(
    fixture: &Fixture,
    source: &str,
    cx: &mut TestAppContext,
) -> value_flow::ValueTrace {
    fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(source.rfind("value").expect("use")),
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("module trace")
}

async fn cargo_fixture(
    manifest: &str,
    location: &str,
    source: &str,
    cx: &mut TestAppContext,
) -> Fixture {
    let fixture = Fixture::at(
        false,
        true,
        &[
            ("Cargo.toml", CARGO_ROOT),
            ("packages/app/Cargo.toml", manifest),
            (
                "packages/math/Cargo.toml",
                "[package]\nname='price-math'\nversion='0.1.0'\n",
            ),
            (location, source),
            (CARGO_TARGET, CARGO_MATH),
        ],
        location,
        false,
        cx,
    )
    .await;
    mock_module_call(
        &fixture,
        location,
        source,
        "total",
        CARGO_TARGET,
        CARGO_MATH,
        "total",
    );
    fixture
}

fn assert_no_module_target(
    fixture: &Fixture,
    result: &value_flow::ValueTrace,
    target: &str,
    cx: &TestAppContext,
) {
    cx.read(|cx| {
        let (trace, documents) = result.checked(&fixture.project, cx).expect("current");
        assert!(trace.incomplete, "{trace:?}");
        assert_eq!(documents.len(), 1, "{trace:?}");
        let owner = fixture.project.read(cx);
        let path = owner
            .find_project_path(&Path::new(path!("/trace")).join(target), cx)
            .expect("target path");
        assert!(
            owner.get_open_buffer(&path, cx).is_none(),
            "opened a disallowed package"
        );
    })
}

#[gpui::test]
async fn cargo_workspace_rejects_missing_dependency_and_wrong_alias_before_open(
    cx: &mut TestAppContext,
) {
    for (manifest, code) in [
        (CARGO_APP.to_owned(), CARGO_USE.to_owned()),
        (
            format!("{CARGO_APP}[dev-dependencies]\ncosts.workspace=true\n"),
            CARGO_USE.to_owned(),
        ),
        (
            format!("{CARGO_APP}[dependencies]\ncosts.workspace=true\n"),
            CARGO_USE.replace("costs::", "other::"),
        ),
        (
            format!("{CARGO_APP}[dependencies]\ncosts={{path='../../../escape'}}\n"),
            CARGO_USE.to_owned(),
        ),
    ] {
        let fixture = cargo_fixture(&manifest, CARGO_CLIENT, &code, cx).await;
        let result = module_sources(&fixture, &code, cx).await;
        assert_no_module_target(&fixture, &result, CARGO_TARGET, cx);
    }
}

#[gpui::test]
async fn cargo_workspace_inherited_path_round_trip_and_nearer_manifest_invalidation(
    cx: &mut TestAppContext,
) {
    let manifest = format!("{CARGO_APP}[dependencies]\ncosts.workspace=true\n");
    let fixture = cargo_fixture(&manifest, CARGO_CLIENT, CARGO_USE, cx).await;
    let result = module_sources(&fixture, CARGO_USE, cx).await;
    let leaf = cx.read(|cx| {
        let (trace, docs) = result.checked(&fixture.project, cx).expect("current");
        assert!(
            trace
                .steps
                .iter()
                .any(|s| s.document == 1 && s.kind == language::value_flow::Kind::Parameter),
            "{trace:?}"
        );
        docs.get(1).expect("target").clone()
    });
    let inverse = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                leaf.clone(),
                leaf.read(cx)
                    .anchor_after(CARGO_MATH.find("input").expect("parameter")),
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("inverse");
    cx.read(|cx| {
        let (flow, docs) = inverse.checked(&fixture.project, cx).expect("current");
        assert!(
            flow.steps
                .iter()
                .any(|s| docs.get(s.document) == Some(&fixture.source)
                    && s.kind == language::value_flow::Kind::Parameter),
            "{flow:?}"
        );
    });
    let fs = fixture
        .project
        .read_with(cx, |project, _| project.fs().as_fake());
    fs.insert_file(
        path!("/trace/packages/math/src/Cargo.toml"),
        b"[package]\nname='other'".to_vec(),
    )
    .await;
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(!result.current(&fixture.project, cx));
        assert!(!inverse.current(&fixture.project, cx));
    });
}

#[gpui::test]
async fn cargo_workspace_dev_dependency_is_available_in_integration_tests_only(
    cx: &mut TestAppContext,
) {
    let manifest = format!("{CARGO_APP}[dev-dependencies]\ncosts.workspace=true\n");
    let code = "use costs::total as cost; fn charge(amount:i32) -> i32 { let value = cost(amount); value }";
    let path = "packages/app/tests/cost.rs";
    let fixture = cargo_fixture(&manifest, path, code, cx).await;
    mock_module_call(
        &fixture,
        path,
        code,
        "cost",
        CARGO_TARGET,
        CARGO_MATH,
        "total",
    );
    let trace = module_sources(&fixture, code, cx).await;
    cx.read(|cx| {
        let (flow, docs) = trace.checked(&fixture.project, cx).expect("current");
        assert_eq!(docs.len(), 2, "{flow:?}");
        assert!(
            flow.steps
                .iter()
                .any(|s| s.document == 1 && s.kind == language::value_flow::Kind::Parameter),
            "{flow:?}"
        );
    });
}

#[gpui::test]
async fn cargo_workspace_library_inside_tests_does_not_gain_dev_dependencies(
    cx: &mut TestAppContext,
) {
    let manifest = format!(
        "{CARGO_APP}[lib]\npath='tests/api.rs'\n[dev-dependencies]\ncosts.workspace=true\n"
    );
    let fixture = cargo_fixture(&manifest, "packages/app/tests/api.rs", CARGO_USE, cx).await;
    let result = module_sources(&fixture, CARGO_USE, cx).await;
    assert_no_module_target(&fixture, &result, CARGO_TARGET, cx);
}

#[gpui::test]
async fn cargo_workspace_ignores_unrelated_edits_but_rejects_dirty_ownership(
    cx: &mut TestAppContext,
) {
    let manifest = format!("{CARGO_APP}[dependencies]\ncosts.workspace=true\n");
    let fixture = cargo_fixture(&manifest, CARGO_CLIENT, CARGO_USE, cx).await;
    let file = fixture
        .project
        .update(cx, |owner, cx| {
            owner.open_local_buffer(path!("/trace/packages/app/Cargo.toml"), cx)
        })
        .await
        .expect("open manifest");
    cx.run_until_parked();
    let trace = module_sources(&fixture, CARGO_USE, cx).await;
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    fs.insert_file(path!("/trace/unrelated.rs"), b"fn unrelated() {}".to_vec())
        .await;
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            trace
                .checked(&fixture.project, cx)
                .expect("still current")
                .1
                .len(),
            2
        );
    });
    file.update(cx, |buffer, cx| buffer.set_text(CARGO_APP, cx));
    cx.run_until_parked();
    assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
    let restricted = module_sources(&fixture, CARGO_USE, cx).await;
    cx.read(|cx| {
        let (flow, docs) = restricted
            .checked(&fixture.project, cx)
            .expect("local result");
        assert!(flow.incomplete);
        assert_eq!(docs.len(), 1);
    });
}

#[gpui::test]
async fn cargo_workspace_discards_late_definition_after_dependency_change(cx: &mut TestAppContext) {
    let manifest = format!("{CARGO_APP}[dependencies]\ncosts.workspace=true\n");
    let fixture = cargo_fixture(&manifest, CARGO_CLIENT, CARGO_USE, cx).await;
    let (started, received) = async_channel::bounded(1);
    let (reply, paused) = async_channel::bounded(1);
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |_, _| {
            let started = started.clone();
            let paused = paused.clone();
            async move {
                started.send(()).await?;
                paused.recv().await?;
                Ok(json!(function_location(CARGO_TARGET, CARGO_MATH, "total")))
            }
        });
    let task = fixture.project.update(cx, |owner, cx| {
        owner.trace_values(
            fixture.source.clone(),
            fixture
                .source
                .read(cx)
                .anchor_after(CARGO_USE.rfind("value").expect("use")),
            language::value_flow::Direction::Sources,
            cx,
        )
    });
    received.recv().await.expect("pending definition");
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    let path = path!("/trace/packages/app/Cargo.toml");
    fs.insert_file(path, CARGO_APP.as_bytes().to_vec()).await;
    cx.run_until_parked();
    fs.insert_file(path, manifest.into_bytes()).await;
    cx.run_until_parked();
    if let Err(error) = reply.try_send(()) {
        assert!(error.is_closed(), "unexpected duplicate response");
    }
    assert!(
        task.await.is_err(),
        "an older server reply crossed a manifest change"
    );
    cx.read(|cx| {
        let owner = fixture.project.read(cx);
        let target = owner
            .find_project_path(&Path::new(path!("/trace")).join(CARGO_TARGET), cx)
            .expect("project path");
        assert!(owner.get_open_buffer(&target, cx).is_none());
    });
}

#[gpui::test]
async fn cargo_workspace_rejects_changed_or_linked_manifests(cx: &mut TestAppContext) {
    let manifest = format!("{CARGO_APP}[dependencies]\ncosts.workspace=true\n");
    let fixture = cargo_fixture(&manifest, CARGO_CLIENT, CARGO_USE, cx).await;
    let result = module_sources(&fixture, CARGO_USE, cx).await;
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    let path = path!("/trace/packages/app/Cargo.toml");
    fs.insert_file(path, CARGO_APP.as_bytes().to_vec()).await;
    cx.run_until_parked();
    assert!(!cx.read(|cx| result.current(&fixture.project, cx)));
    drop(result);
    fs.insert_file(path!("/external.toml"), manifest.as_bytes().to_vec())
        .await;
    fs.insert_symlink(path, Path::new(path!("/external.toml")).to_owned())
        .await;
    cx.run_until_parked();
    let result = module_sources(&fixture, CARGO_USE, cx).await;
    assert_no_module_target(&fixture, &result, CARGO_TARGET, cx);
}

const NPM_ROOT: &str = r#"{"private":true,"workspaces":["packages/*"]}"#;
const NPM_APP: &str =
    r#"{"name":"@store/app","version":"1.0.0","dependencies":{"@store/math":"^1.0.0"}}"#;
const NPM_DEV: &str =
    r#"{"name":"@store/app","version":"1.0.0","devDependencies":{"@store/math":"^1.0.0"}}"#;
const NPM_MATH: &str = r#"{"name":"@store/math","version":"1.2.0","exports":{".":"./src/index.ts","./cost":"./src/total.ts"}}"#;
const TSX_USE: &str = "import { total as price } from '@store/math/cost'; export function view(count: number) { const value = price(count); return value; }";
const TS_IMPL: &str = "export function total(input: number) { return input + 7; }";
const TS_CALLER: &str = "packages/app/src/view.tsx";
const TS_TARGET: &str = "packages/math/src/total.ts";

async fn npm_fixture(
    manifest: &str,
    caller: &str,
    source: &str,
    extra: &[(&str, &str)],
    cx: &mut TestAppContext,
) -> Fixture {
    let mut files = vec![
        ("package.json", NPM_ROOT),
        ("packages/app/package.json", manifest),
        ("packages/math/package.json", NPM_MATH),
        (caller, source),
        (TS_TARGET, TS_IMPL),
        ("packages/math/src/index.ts", TS_IMPL),
    ];
    files.extend_from_slice(extra);
    let fixture = Fixture::at(true, true, &files, caller, false, cx).await;
    mock_module_call(
        &fixture, caller, source, "price", TS_TARGET, TS_IMPL, "total",
    );
    fixture
}

#[gpui::test]
async fn npm_workspace_tsx_crosses_only_an_exported_subpath_and_rechecks_references(
    cx: &mut TestAppContext,
) {
    let fixture = npm_fixture(NPM_APP, TS_CALLER, TSX_USE, &[], cx).await;
    let result = module_sources(&fixture, TSX_USE, cx).await;
    let target = cx.read(|cx| {
        let (trace, docs) = result.checked(&fixture.project, cx).expect("current");
        assert!(
            trace.steps.iter().any(
                |step| step.document == 1 && step.kind == language::value_flow::Kind::Parameter
            ),
            "{trace:?}"
        );
        docs.get(1).expect("target").clone()
    });
    let reverse = fixture
        .project
        .update(cx, |owner, cx| {
            let anchor = target
                .read(cx)
                .anchor_after(TS_IMPL.find("input").expect("parameter"));
            owner.trace_values(
                target.clone(),
                anchor,
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("incoming");
    cx.read(|cx| {
        let (trace, docs) = reverse.checked(&fixture.project, cx).expect("current");
        assert!(
            trace
                .steps
                .iter()
                .any(|s| docs.get(s.document) == Some(&fixture.source)
                    && s.kind == language::value_flow::Kind::Parameter),
            "{trace:?}"
        );
    });
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    fs.insert_file(
        path!("/trace/packages/math/package.json"),
        br#"{"name":"@store/math","version":"1.2.0","exports":{}}"#.to_vec(),
    )
    .await;
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(!result.current(&fixture.project, cx));
        assert!(!reverse.current(&fixture.project, cx));
    });
}

#[gpui::test]
async fn npm_workspace_denies_wrong_entry_missing_edge_and_duplicate_member(
    cx: &mut TestAppContext,
) {
    for (manifest, code, extra) in [
        (NPM_APP, TSX_USE.replace("/cost", ""), vec![]),
        (
            NPM_APP,
            TSX_USE.replace("@store/math/cost", "../../math/src/total"),
            vec![],
        ),
        (NPM_DEV, TSX_USE.to_owned(), vec![]),
        (r#"{"name":"@store/app"}"#, TSX_USE.to_owned(), vec![]),
        (
            NPM_APP,
            TSX_USE.to_owned(),
            vec![("packages/duplicate/package.json", NPM_MATH)],
        ),
    ] {
        let fixture = npm_fixture(manifest, TS_CALLER, &code, &extra, cx).await;
        let result = module_sources(&fixture, &code, cx).await;
        assert_no_module_target(&fixture, &result, TS_TARGET, cx);
    }
}

#[gpui::test]
async fn npm_workspace_rejects_unlisted_peer_added_after_lookup(cx: &mut TestAppContext) {
    use fs::Fs as _;
    let caller = "packages/app/tests/view.test.tsx";
    let fixture = npm_fixture(NPM_DEV, caller, TSX_USE, &[], cx).await;
    let trace = module_sources(&fixture, TSX_USE, cx).await;
    assert_eq!(
        cx.read(|cx| trace
            .checked(&fixture.project, cx)
            .expect("current")
            .1
            .len()),
        2
    );
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    fs.create_dir(Path::new(path!("/trace/packages/duplicate")))
        .await
        .expect("new package");
    fs.insert_file(
        path!("/trace/packages/duplicate/package.json"),
        NPM_MATH.as_bytes().to_vec(),
    )
    .await;
    cx.run_until_parked();
    assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
}

#[gpui::test]
async fn npm_workspace_does_not_assume_hidden_members_are_unique(cx: &mut TestAppContext) {
    let fixture = npm_fixture(
        NPM_APP,
        TS_CALLER,
        TSX_USE,
        &[("packages/omitted-package/package.json", NPM_MATH)],
        cx,
    )
    .await;
    let result = module_sources(&fixture, TSX_USE, cx).await;
    assert_no_module_target(&fixture, &result, TS_TARGET, cx);
}

#[gpui::test]
async fn npm_workspace_test_path_exported_in_production_cannot_use_dev_dependencies(
    cx: &mut TestAppContext,
) {
    let manifest = r#"{"name":"@store/app","exports":{".":"./tests/api.tsx"},"devDependencies":{"@store/math":"^1.0.0"}}"#;
    let fixture = npm_fixture(manifest, "packages/app/tests/api.tsx", TSX_USE, &[], cx).await;
    let result = module_sources(&fixture, TSX_USE, cx).await;
    assert_no_module_target(&fixture, &result, TS_TARGET, cx);
}

#[gpui::test]
async fn npm_workspace_same_package_ts_to_tsx_and_dirty_manifest(cx: &mut TestAppContext) {
    let source = "import { total as price } from './view'; export function check(count: number) { const value = price(count); return value; }";
    let caller = "app/src/check.ts";
    let target = "app/src/view.tsx";
    let fixture = Fixture::at(
        true,
        true,
        &[
            ("app/package.json", r#"{"name":"app"}"#),
            (caller, source),
            (target, TS_IMPL),
        ],
        caller,
        false,
        cx,
    )
    .await;
    mock_module_call(&fixture, caller, source, "price", target, TS_IMPL, "total");
    let manifest = fixture
        .project
        .update(cx, |owner, cx| {
            owner.open_local_buffer(path!("/trace/app/package.json"), cx)
        })
        .await
        .expect("open");
    cx.run_until_parked();
    let result = module_sources(&fixture, source, cx).await;
    cx.read(|cx| {
        let (trace, docs) = result.checked(&fixture.project, cx).expect("current");
        assert_eq!(docs.len(), 2, "{trace:?}");
        assert!(
            trace.steps.iter().any(
                |step| step.document == 1 && step.kind == language::value_flow::Kind::Parameter
            )
        );
    });
    manifest.update(cx, |file, cx| file.set_text(r#"{"name":"changed"}"#, cx));
    cx.run_until_parked();
    assert!(!cx.read(|cx| result.current(&fixture.project, cx)));
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires real TypeScript sources, controlled manifests and captured language service ranges"]
async fn benchmark_npm_workspace_value_flow(cx: &mut TestAppContext) {
    replay_package_call("LUMA_TS_FLOW_FIXTURE", true, cx).await;
}

#[cfg(unix)]
async fn replay_package_call(variable: &str, typescript: bool, cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let path =
        std::env::var_os(variable).expect("captured LSP call and original workspace sources");
    let capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("read capture")).expect("capture");
    let caller = capture["caller"].as_str().expect("caller");
    let callee = capture["callee"].as_str().expect("callee");
    let parameter = capture["parameter"]
        .as_str()
        .expect("destination parameter");
    let offset = capture["offset"].as_u64().expect("selected source") as usize;
    let files = capture["files"]
        .as_object()
        .expect("workspace snapshot")
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str().expect("text file")))
        .collect::<Vec<_>>();
    let fixture = Fixture::configured(
        typescript,
        true,
        &files,
        caller,
        true,
        capture.get("cargo").map(RustLaunch::new),
        cx,
    )
    .await;
    let location = |file: &str, key: &str| {
        lsp::Location::new(
            uri(file).parse().expect("local URI"),
            serde_json::from_value(capture[key].clone()).expect("LSP range"),
        )
    };
    mock_module_locations(
        &fixture,
        location(caller, "reference"),
        location(callee, "declaration"),
    );
    check_replay_corpus(&fixture.project, cx);
    let start = std::time::Instant::now();
    let result = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                fixture.source.clone(),
                fixture.source.read(cx).anchor_after(offset),
                Direction::Sinks,
                cx,
            )
        })
        .await
        .expect("trace into dependency");
    let (leaf, input) = cx.read(|cx| {
        let (trace, docs) = result.checked(&fixture.project, cx).expect("fresh");
        let leaf = docs.get(1).expect("dependency").clone();
        assert_eq!(
            leaf.read(cx)
                .file()
                .expect("selected entry")
                .path()
                .as_unix_str(),
            callee
        );
        let text = leaf.read(cx).text();
        assert_eq!(
            text,
            capture["files"][callee].as_str().expect("definition text")
        );
        let step = trace
            .steps
            .iter()
            .find(|s| {
                s.document == 1
                    && s.kind == Kind::Parameter
                    && text.get(s.range.clone()) == Some(parameter)
            })
            .expect("parameter mapping");
        eprintln!(
            "PACKAGE_REPLAY fixture={variable} direction=outgoing files={} steps={} elapsed_us={}",
            docs.len(),
            trace.steps.len(),
            start.elapsed().as_micros()
        );
        (leaf, step.range.start)
    });
    let start = std::time::Instant::now();
    let reverse = fixture
        .project
        .update(cx, |owner, cx| {
            owner.trace_values(
                leaf.clone(),
                leaf.read(cx).anchor_after(input),
                Direction::Sources,
                cx,
            )
        })
        .await
        .expect("trace to caller");
    cx.read(|cx| {
        let (trace, docs) = reverse.checked(&fixture.project, cx).expect("reverse");
        assert!(
            trace
                .steps
                .iter()
                .any(|step| docs.get(step.document) == Some(&fixture.source)
                    && step.kind == Kind::Parameter
                    && step.range.contains(&offset)),
            "{trace:?}"
        );
        eprintln!(
            "PACKAGE_REPLAY fixture={variable} direction=incoming files={} steps={} elapsed_us={}",
            docs.len(),
            trace.steps.len(),
            start.elapsed().as_micros()
        );
    });
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires original IntelliJ dist-tools sources and captured rust-analyzer ranges"]
async fn benchmark_cargo_workspace_value_flow(cx: &mut TestAppContext) {
    replay_package_call("LUMA_RUST_FLOW_FIXTURE", false, cx).await;
}

#[cfg(unix)]
async fn add_replay_corpus(fs: &FakeFs, root: &Path) {
    let Some(corpus) = std::env::var_os("LUMA_VALUE_FLOW_CORPUS") else {
        return;
    };
    let corpus = Path::new(&corpus);
    assert!(corpus.is_absolute() && corpus.ends_with("luma-native-fixtures/corpus"));
    assert_eq!(
        corpus.canonicalize().expect("isolated source snapshot"),
        corpus
    );
    assert!(corpus.join("crates/editor/src/editor_tests.rs").is_file());
    assert!(
        corpus
            .join("intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java")
            .is_file()
    );
    fs.insert_tree_from_real_fs(root.join("background"), corpus)
        .await;
}

#[cfg(unix)]
fn check_replay_corpus(project: &Entity<Project>, cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_VALUE_FLOW_CORPUS").is_none() {
        return;
    }
    cx.run_until_parked();
    let files = project.read_with(cx, |owner, cx| {
        owner
            .visible_worktrees(cx)
            .next()
            .expect("visible corpus")
            .read(cx)
            .snapshot()
            .visible_file_count()
    });
    assert!(files >= 16212, "incomplete corpus: {files}");
    eprintln!("VALUE_FLOW_CORPUS visible={files}");
}

#[cfg(unix)]
async fn jdt_fixture(
    capture: &Value,
    cx: &mut TestAppContext,
) -> (Fixture, worktree::WorktreeId, Vec<String>) {
    use fs::Fs as _;
    let grammar_path =
        std::path::PathBuf::from(std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").expect("Java grammar"));
    let grammar = language::with_parser(|parser| {
        let mut store = parser.take_wasm_store().expect("WASM enabled");
        let name = grammar_path
            .file_stem()
            .and_then(|name| name.to_str())
            .expect("name");
        let result = store.load_language(
            name.trim_start_matches("tree-sitter-"),
            &std::fs::read(&grammar_path).expect("grammar"),
        );
        parser.set_wasm_store(store).expect("restore parser");
        result.expect("Java parser")
    });
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings.update_user_settings(cx, |user| user.project.worktree.file_scan_depth = Some(0));
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        trusted_worktrees::init(Default::default(), cx);
    });
    let root = Path::new("/fixture");
    let fs = FakeFs::new(cx.executor());
    if capture.get("implementations").is_some() {
        add_replay_corpus(&fs, root).await;
    }
    let mut urls = Vec::new();
    let mut entries = serde_json::Map::new();
    let modules = capture["model"].as_array().expect("imports");
    for module in modules {
        let directory = root.join(
            module["project"]
                .as_str()
                .expect("module path")
                .trim_matches('/'),
        );
        let uri = url::Url::from_directory_path(directory).expect("module URI");
        entries.insert(uri.to_string(), module["settings"].clone());
    }
    for (index, relative) in capture["files"]
        .as_array()
        .expect("sources")
        .iter()
        .enumerate()
    {
        let relative = Path::new(relative.as_str().expect("path"));
        let file = if capture.get("implementations").is_some() {
            root.join(relative)
        } else {
            let unit = modules.get(index).expect("module")["project"]
                .as_str()
                .expect("module path");
            root.join(unit.trim_matches('/'))
                .join("src/com/intellij/openapi/util/text")
                .join(relative.file_name().expect("file name"))
        };
        let contents = capture["texts"][index].as_str().expect("source text");
        fs.create_dir(file.parent().expect("source root"))
            .await
            .expect("parents");
        fs.insert_file(&file, contents.as_bytes().to_owned()).await;
        urls.push(
            lsp::Uri::from_file_path(&file)
                .expect("file URI")
                .as_str()
                .to_owned(),
        );
    }
    let project = Project::test_with_worktree_trust(fs, [root], cx).await;
    let roots = capture["roots"].clone();
    let (store, tree, mut servers) = project.read_with(cx, |project, cx| {
        project.languages().add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(grammar),
        )));
        let servers = project.languages().register_fake_lsp(
            "Java",
            FakeLspAdapter {
                name: "jdtls",
                initializer: Some(Box::new(move |server| {
                    let roots = roots.clone();
                    let entries = entries.clone();
                    server.set_request_handler::<request::ExecuteCommand, _, _>(
                        move |params, _| {
                            let value = match params.command.as_str() {
                                "java.project.getAll" => json!(entries.keys().collect::<Vec<_>>()),
                                "java.project.listSourcePaths" => roots.clone(),
                                "java.project.getSettings" => entries
                                    .get(
                                        params
                                            .arguments
                                            .first()
                                            .and_then(Value::as_str)
                                            .expect("project"),
                                    )
                                    .cloned()
                                    .expect("settings"),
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
                    definition_provider: Some(lsp::OneOf::Left(true)),
                    implementation_provider: capture
                        .get("implementations")
                        .map(|_| lsp::ImplementationProviderCapability::Simple(true)),
                    references_provider: capture.get("reverse").map(|_| lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        (
            project.worktree_store(),
            project
                .visible_worktrees(cx)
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
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            })
    });
    let first = url::Url::parse(urls.first().expect("source"))
        .expect("URI")
        .to_file_path()
        .expect("local path");
    let (source, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(first, cx)
        })
        .await
        .expect("open");
    let peer = servers.next().await.expect("JDT");
    (
        Fixture {
            project,
            source,
            server: peer,
            _registration: _handle,
        },
        tree,
        urls,
    )
}

#[cfg(unix)]
async fn start_jdt(fixture: &mut Fixture, tree: worktree::WorktreeId, cx: &mut TestAppContext) {
    fixture
        .server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(fixture.project.read_with(cx, |project, _| matches!(
        project.java_semantic_state(tree, None),
        JavaSemanticState::Ready(_)
    )));
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires captured JDT project settings, definition ranges, matching sources and a Java grammar"]
async fn benchmark_jdt_module_value_flow(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let path = std::env::var_os("LUMA_REAL_FLOW_FIXTURE").expect("JDT replay");
    let capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("read replay")).expect("replay format");
    let (mut fixture, tree, urls) = jdt_fixture(&capture, cx).await;
    let sources = urls
        .iter()
        .map(|raw| {
            url::Url::parse(raw)
                .expect("project URI")
                .to_file_path()
                .expect("file")
        })
        .collect::<Vec<_>>();
    let bindings = capture["bindings"].clone();
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |params, _| {
            let matched = bindings.as_array().expect("bindings").iter().find(|row| {
                row["position"] == params["position"]
                    && urls
                        .get(row["caller"].as_u64().expect("caller") as usize)
                        .map(String::as_str)
                        == params["textDocument"]["uri"].as_str()
            });
            eprintln!(
                "JDT definition {} known={}",
                params["position"],
                matched.is_some()
            );
            let target = matched
            .map(|row| {
                json!({
                    "uri":urls.get(row["callee"].as_u64().expect("callee") as usize).expect("URI"),
                    "range":row["target"]
                })
            })
            .unwrap_or(Value::Null);
            async move { Ok(target) }
        });
    start_jdt(&mut fixture, tree, cx).await;
    let Fixture {
        project,
        source,
        _registration,
        ..
    } = fixture;
    project.read_with(cx, |project, cx| {
        let model = project
            .java_project(tree)
            .and_then(|state| state.snapshot())
            .expect("imported model");
        for pair in sources.windows(2) {
            let [caller, callee] = pair else {
                unreachable!()
            };
            assert!(
                model.permits_value_flow(caller, callee),
                "module visibility {caller:?} → {callee:?}"
            );
            let path = project
                .find_project_path(callee, cx)
                .expect("relative path");
            assert!(
                can_inspect_source(project, &path, false, cx)
                    || crate::symbol_index::pending_source_directory(project, &path, cx).is_some(),
                "not visible or discoverable {path:?}"
            );
        }
    });
    let start = std::time::Instant::now();
    let trace = project
        .update(cx, |project, cx| {
            project.trace_values(
                source.clone(),
                source
                    .read(cx)
                    .anchor_after(capture["offset"].as_u64().expect("offset") as usize),
                Direction::Sinks,
                cx,
            )
        })
        .await
        .expect("multi-module trace");
    cx.read(|cx| {
        let (flow, docs) = trace.checked(&project, cx).expect("valid");
        assert_eq!(docs.len(), 3, "{flow:?}");
        let owner = project.read(cx);
        for source in &sources {
            let path = owner.find_project_path(source, cx).expect("relative");
            assert!(owner.entry_for_path(&path, cx).is_some());
            assert!(can_inspect_source(owner, &path, false, cx));
        }
        for document in 0..3 {
            assert!(
                flow.steps
                    .iter()
                    .any(|item| item.document == document && item.kind == Kind::Parameter)
            );
            assert!(
                flow.steps
                    .iter()
                    .any(|item| item.document == document && item.kind == Kind::Return)
            );
        }
        eprintln!(
            "JDT_REPLAY modules={} steps={} elapsed_us={}",
            docs.len(),
            flow.steps.len(),
            start.elapsed().as_micros()
        );
    });
    project.update(cx, |project, cx| project.refresh_java_project(tree, cx));
    assert!(!cx.read(|cx| trace.current(&project, cx)));
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires IntelliJ sources, captured JDT implementation responses and a Java grammar"]
async fn benchmark_jdt_dispatch_value_flow(cx: &mut TestAppContext) {
    use language::value_flow::{Direction, Kind};
    let path = std::env::var_os("LUMA_DISPATCH_FIXTURE").expect("JDT implementation replay");
    let capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("read replay")).expect("replay format");
    let (mut fixture, tree, urls) = jdt_fixture(&capture, cx).await;
    let location = |row: &Value| {
        let document = row["document"].as_u64().expect("source") as usize;
        let range = serde_json::from_value(row["range"].clone()).expect("JDT range");
        lsp::Location::new(
            urls.get(document)
                .expect("URI")
                .parse()
                .expect("source URI"),
            range,
        )
    };
    let declaration = location(&capture["definition"][0]);
    let caller = urls.first().expect("caller").clone();
    let position = capture["position"].clone();
    let target = json!(declaration);
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |params, _| {
            let at_call = params["textDocument"]["uri"] == caller && params["position"] == position;
            let target = if at_call { target.clone() } else { Value::Null };
            async move { Ok(target) }
        });
    let implementations = capture["implementations"]
        .as_array()
        .expect("implementations")
        .iter()
        .map(location)
        .collect::<Vec<_>>();
    assert_eq!(implementations.len(), 3);
    let incoming = implementations
        .iter()
        .zip(capture["reverse"].as_array().expect("uses"))
        .map(|(origin, refs)| {
            (
                origin.clone(),
                refs.as_array()
                    .expect("references")
                    .iter()
                    .map(location)
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>(move |params, _| {
            let position = params.text_document_position_params;
            assert_eq!(position.text_document.uri, declaration.uri);
            assert_eq!(position.position, declaration.range.start);
            let rows = implementations.clone();
            async move { Ok(Some(lsp::GotoDefinitionResponse::Array(rows))) }
        });
    fixture
        .server
        .set_request_handler::<request::References, _, _>(move |params, _| {
            let position = params.text_document_position;
            let rows = incoming
                .iter()
                .find(|(origin, _)| {
                    position.text_document.uri == origin.uri
                        && position.position == origin.range.start
                })
                .map(|(_, rows)| rows.clone())
                .unwrap_or_default();
            async move { Ok(Some(rows)) }
        });
    start_jdt(&mut fixture, tree, cx).await;
    check_replay_corpus(&fixture.project, cx);
    let start = std::time::Instant::now();
    let trace = fixture
        .project
        .update(cx, |owner, cx| {
            let offset = fixture
                .source
                .read(cx)
                .text()
                .find("char c,")
                .expect("parameter")
                + 5;
            owner.trace_values(
                fixture.source.clone(),
                fixture.source.read(cx).anchor_after(offset),
                Direction::Sinks,
                cx,
            )
        })
        .await
        .expect("trace");
    let candidates = cx.read(|cx| {
        let (flow, docs) = trace.checked(&fixture.project, cx).expect("valid dispatch");
        let implementations = flow
            .steps
            .iter()
            .filter(|step| step.kind == Kind::Parameter && step.dispatch.is_some())
            .map(|step| {
                let edge = step.dispatch.as_ref().expect("implementation");
                assert_eq!(step.document, edge.implementation);
                assert!(step.conditional);
                let buffer = docs.get(step.document).expect("implementation");
                assert_eq!(buffer.read(cx).text().get(step.range.clone()), Some("c"));
                (buffer.clone(), step.range.start)
            })
            .collect::<Vec<_>>();
        assert_eq!(docs.len(), 5, "{flow:?}");
        assert_eq!(implementations.len(), 3, "{flow:?}");
        eprintln!(
            "JDT_DISPATCH docs={} steps={} branches={} elapsed_us={}",
            docs.len(),
            flow.steps.len(),
            implementations.len(),
            start.elapsed().as_micros()
        );
        implementations
    });
    for (candidate, offset) in candidates {
        let reverse = fixture
            .project
            .update(cx, |owner, cx| {
                owner.trace_values(
                    candidate.clone(),
                    candidate.read(cx).anchor_after(offset),
                    Direction::Sources,
                    cx,
                )
            })
            .await
            .expect("reverse");
        cx.read(|cx| {
            let (flow, docs) = reverse
                .checked(&fixture.project, cx)
                .expect("reverse current");
            assert!(
                flow.steps
                    .iter()
                    .any(|step| docs.get(step.document) == Some(&fixture.source)
                        && step.dispatch.is_some()
                        && step.kind == Kind::Parameter),
                "{flow:?}"
            );
        });
    }
    fixture
        .project
        .update(cx, |owner, cx| owner.refresh_java_project(tree, cx));
    assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
}

#[gpui::test]
async fn value_flow_local_result_stays_expired_after_trust_is_restored(cx: &mut TestAppContext) {
    let fixture = Fixture::new(false, cx).await;
    let code = "fn quote() { let units = 7; let price = units; }";
    fixture
        .source
        .update(cx, |buffer, cx| buffer.set_text(code, cx));
    cx.run_until_parked();
    let trace = fixture
        .project
        .update(cx, |project, cx| {
            project.trace_values(
                fixture.source.clone(),
                fixture
                    .source
                    .read(cx)
                    .anchor_after(code.rfind("units").expect("read")),
                language::value_flow::Direction::Sources,
                cx,
            )
        })
        .await
        .expect("local source");
    assert!(cx.read(|cx| trace.current(&fixture.project, cx)));
    cx.update(|cx| {
        let owner = fixture.project.read(cx);
        let store = owner.worktree_store();
        let tree = owner
            .visible_worktrees(cx)
            .next()
            .expect("tree")
            .read(cx)
            .id();
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        trust.update(cx, |trust, cx| {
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
    cx.run_until_parked();
    assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
}

mod conditional_tests {
    mod lifecycle;

    use super::*;

    const TARGET_DEPENDENCY: &str = r#"
[features]
default = ["native"]
native = ["dep:costs"]
[target.'cfg(all(unix, target_os = "linux"))'.dependencies]
costs = { workspace = true, optional = true }
"#;

    fn linux() -> Value {
        json!({"target":"x86_64-unknown-linux-gnu","features":["native"],"noDefaultFeatures":true})
    }

    async fn feature_fixture(options: Option<RustLaunch<'_>>, cx: &mut TestAppContext) -> Fixture {
        let manifest = format!("{CARGO_APP}{TARGET_DEPENDENCY}");
        let fixture = Fixture::configured(
            false,
            true,
            &[
                ("Cargo.toml", CARGO_ROOT),
                ("packages/app/Cargo.toml", &manifest),
                (
                    "packages/math/Cargo.toml",
                    "[package]\nname='price-math'\nversion='0.1.0'\n",
                ),
                (CARGO_CLIENT, CARGO_USE),
                (CARGO_TARGET, CARGO_MATH),
            ],
            CARGO_CLIENT,
            false,
            options,
            cx,
        )
        .await;
        mock_module_call(
            &fixture,
            CARGO_CLIENT,
            CARGO_USE,
            "total",
            CARGO_TARGET,
            CARGO_MATH,
            "total",
        );
        fixture
    }

    #[gpui::test]
    async fn cargo_workspace_uses_the_selected_target_and_retires_changed_options(
        cx: &mut TestAppContext,
    ) {
        let fixture = feature_fixture(Some(RustLaunch::new(&linux())), cx).await;
        let result = module_sources(&fixture, CARGO_USE, cx).await;
        cx.read(|cx| {
            let (flow, docs) = result.checked(&fixture.project, cx).expect("current");
            assert_eq!(docs.len(), 2, "{flow:?}");
            assert!(flow.steps.iter().any(
                |step| step.document == 1 && step.kind == language::value_flow::Kind::Parameter
            ));
        });
        for features in [json!([]), json!(["native"])] {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |user| {
                    let mut cargo = linux();
                    cargo["features"] = features;
                    user.project
                        .lsp
                        .0
                        .entry("rust-analyzer".into())
                        .or_default()
                        .initialization_options = Some(json!({ "cargo": cargo }));
                });
            });
            assert!(!cx.read(|cx| result.current(&fixture.project, cx)));
        }
    }

    #[gpui::test]
    async fn cargo_workspace_restarts_the_selected_service_without_reusing_old_evidence(
        cx: &mut TestAppContext,
    ) {
        let mut fixture = feature_fixture(Some(RustLaunch::new(&linux())), cx).await;
        let original = module_sources(&fixture, CARGO_USE, cx).await;
        let previous = fixture.server.server.server_id();
        let mut replacements = fixture.project.update(cx, |owner, cx| {
            let server = owner
                .lsp_store()
                .read(cx)
                .language_server_for_id(previous)
                .expect("chosen server");
            let replacements = owner.languages().register_fake_lsp_server(
                lsp::LanguageServerName::new_static("rust-analyzer"),
                server.capabilities(),
                None,
            );
            owner.restart_language_servers_for_buffers(
                vec![fixture.source.clone()],
                Default::default(),
                cx,
            );
            replacements
        });
        fixture.server = replacements.next().await.expect("replacement service");
        cx.run_until_parked();
        assert_ne!(previous, fixture.server.server.server_id());
        assert!(!cx.read(|cx| original.current(&fixture.project, cx)));
        mock_module_call(
            &fixture,
            CARGO_CLIENT,
            CARGO_USE,
            "total",
            CARGO_TARGET,
            CARGO_MATH,
            "total",
        );
        let current = module_sources(&fixture, CARGO_USE, cx).await;
        cx.read(|cx| {
            let (_, docs) = current.checked(&fixture.project, cx).expect("new service");
            assert_eq!(docs.len(), 2);
            assert!(!original.current(&fixture.project, cx));
        });
    }

    #[gpui::test]
    async fn cargo_workspace_rejects_unacknowledged_adapter_overrides(cx: &mut TestAppContext) {
        let launch = RustLaunch {
            cargo: &linux(),
            adapter: Some(json!({"cargo":{"extraArgs":["--no-default-features"]}})),
        };
        let fixture = feature_fixture(Some(launch), cx).await;
        let result = module_sources(&fixture, CARGO_USE, cx).await;
        assert_no_module_target(&fixture, &result, CARGO_TARGET, cx);
    }

    #[gpui::test]
    async fn cargo_workspace_denies_inactive_target_or_features_before_open(
        cx: &mut TestAppContext,
    ) {
        let mut disabled = linux();
        disabled["features"] = json!([]);
        let mut windows = linux();
        windows["target"] = json!("x86_64-pc-windows-msvc");
        for options in [None, Some(&disabled), Some(&windows)] {
            let fixture = feature_fixture(options.map(RustLaunch::new), cx).await;
            let result = module_sources(&fixture, CARGO_USE, cx).await;
            assert_no_module_target(&fixture, &result, CARGO_TARGET, cx);
        }
    }

    const CONFIG: &str = r#"{
        // Select the unbundled source files for the editor.
        "compilerOptions":{
            "moduleResolution":"bundler","module":"ESNext","customConditions":["development"],
        },
    }"#;
    const PRESERVE: &str =
        r#"{"compilerOptions":{"moduleResolution":"bundler","module":"Preserve"}}"#;
    const ENTRIES: &str = r#"{"name":"@store/math","version":"1.2.0","exports":{"./cost":{"development":"./src/total.ts","import":"./src/main.ts","require":"./src/legacy.ts","default":"./src/fallback.ts"}}}"#;
    const LEGACY: &str = "import math = require('@store/math/cost'); export function test(count: number) { const value = math.total(count); return value; }";
    const LEGACY_TARGET: &str = "packages/math/src/legacy.ts";
    const IMPORT_TARGET: &str = "packages/math/src/main.ts";

    async fn export_fixture(
        config: &str,
        source: &str,
        target: &str,
        cx: &mut TestAppContext,
    ) -> Fixture {
        let fixture = Fixture::at(
            true,
            true,
            &[
                ("package.json", NPM_ROOT),
                ("tsconfig.json", config),
                ("packages/app/package.json", NPM_APP),
                ("packages/math/package.json", ENTRIES),
                (TS_CALLER, source),
                (TS_TARGET, TS_IMPL),
                (IMPORT_TARGET, TS_IMPL),
                (LEGACY_TARGET, TS_IMPL),
            ],
            TS_CALLER,
            false,
            cx,
        )
        .await;
        let reference = if source == LEGACY { "total" } else { "price" };
        mock_module_call(
            &fixture, TS_CALLER, source, reference, target, TS_IMPL, "total",
        );
        fixture
    }

    #[gpui::test]
    async fn npm_workspace_resolves_an_export_only_for_the_matching_import_mode(
        cx: &mut TestAppContext,
    ) {
        for (source, target, allowed) in [
            (TSX_USE, IMPORT_TARGET, true),
            (LEGACY, LEGACY_TARGET, true),
            (TSX_USE, LEGACY_TARGET, false),
            (LEGACY, IMPORT_TARGET, false),
        ] {
            let fixture = export_fixture(PRESERVE, source, target, cx).await;
            let result = module_sources(&fixture, source, cx).await;
            if allowed {
                cx.read(|cx| {
                    let (trace, docs) = result.checked(&fixture.project, cx).expect("live");
                    assert_eq!(docs.len(), 2, "{source} {trace:?}");
                    assert!(trace.steps.iter().any(|step| step.document == 1
                        && step.kind == language::value_flow::Kind::Parameter));
                });
            } else {
                assert_no_module_target(&fixture, &result, target, cx);
            }
        }
    }

    #[gpui::test]
    async fn npm_workspace_tracks_nearer_tsconfig_creation_and_does_not_revive_old_hits(
        cx: &mut TestAppContext,
    ) {
        use fs::Fs as _;
        let fixture = export_fixture(CONFIG, TSX_USE, TS_TARGET, cx).await;
        let trace = module_sources(&fixture, TSX_USE, cx).await;
        cx.read(|cx| {
            let (result, docs) = trace.checked(&fixture.project, cx).expect("live");
            assert_eq!(docs.len(), 2, "{result:?}");
        });
        let fs = fixture
            .project
            .read_with(cx, |owner, _| owner.fs().as_fake());
        let nearer = Path::new(path!("/trace/packages/app/tsconfig.json"));
        fs.insert_file(nearer, PRESERVE.as_bytes().to_vec()).await;
        cx.run_until_parked();
        assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
        let changed = module_sources(&fixture, TSX_USE, cx).await;
        cx.read(|cx| {
            let (result, docs) = changed.checked(&fixture.project, cx).expect("current");
            assert!(result.incomplete);
            assert_eq!(docs.len(), 1);
        });
        fs.remove_file(nearer, Default::default())
            .await
            .expect("remove test config");
        cx.run_until_parked();
        assert!(!cx.read(|cx| trace.current(&fixture.project, cx)));
        assert!(!cx.read(|cx| changed.current(&fixture.project, cx)));
        let restored = module_sources(&fixture, TSX_USE, cx).await;
        assert_eq!(
            cx.read(|cx| restored
                .checked(&fixture.project, cx)
                .expect("restored")
                .1
                .len()),
            2
        );
        let config = fixture
            .project
            .update(cx, |owner, cx| {
                owner.open_local_buffer(path!("/trace/tsconfig.json"), cx)
            })
            .await
            .expect("config");
        config.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        assert!(!cx.read(|cx| restored.current(&fixture.project, cx)));
        let dirty = module_sources(&fixture, TSX_USE, cx).await;
        cx.read(|cx| {
            assert_eq!(
                dirty
                    .checked(&fixture.project, cx)
                    .expect("incomplete")
                    .1
                    .len(),
                1
            )
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    #[ignore = "requires the before/after vtsls replies for a recreated tsconfig"]
    async fn replay_npm_workspace_stale_export(cx: &mut TestAppContext) {
        use language::value_flow::{Direction, Kind};
        let read = |key| -> Value {
            let path = std::env::var_os(key).expect("captured vtsls reply");
            serde_json::from_slice(&std::fs::read(path).expect("read reply")).expect("fixture")
        };
        let stale = read("LUMA_NPM_STALE_FLOW");
        let fresh = read("LUMA_TS_FLOW_FIXTURE");
        for key in ["files", "caller", "reference", "offset"] {
            assert_eq!(stale[key], fresh[key]);
        }
        let stale_path = stale["callee"].as_str().expect("stale path");
        let fresh_path = fresh["callee"].as_str().expect("fresh path");
        assert_ne!(stale_path, fresh_path);
        assert_eq!(stale["files"][stale_path], fresh["files"][fresh_path]);
        let files = fresh["files"]
            .as_object()
            .expect("files")
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str().expect("text")))
            .collect::<Vec<_>>();
        let caller = fresh["caller"].as_str().expect("caller");
        let offset = fresh["offset"].as_u64().expect("input") as usize;
        let fixture = Fixture::at(true, true, &files, caller, true, cx).await;
        check_replay_corpus(&fixture.project, cx);
        let resolve = |reply: &Value, cx: &mut TestAppContext| {
            let location = |filename: &str, key: &str| {
                lsp::Location::new(
                    uri(filename).parse().expect("URI"),
                    serde_json::from_value(reply[key].clone()).expect("original range"),
                )
            };
            mock_module_locations(
                &fixture,
                location(caller, "reference"),
                location(reply["callee"].as_str().expect("target"), "declaration"),
            );
            fixture.project.update(cx, |owner, cx| {
                owner.trace_values(
                    fixture.source.clone(),
                    fixture.source.read(cx).anchor_after(offset),
                    Direction::Sinks,
                    cx,
                )
            })
        };
        let rejected = resolve(&stale, cx).await.expect("earlier response");
        assert_no_module_target(&fixture, &rejected, stale_path, cx);
        let current = resolve(&fresh, cx).await.expect("updated response");
        cx.read(|cx| {
            let (flow, docs) = current.checked(&fixture.project, cx).expect("current");
            let target = docs.get(1).expect("selected package").read(cx);
            assert_eq!(
                target.file().expect("target").path().as_unix_str(),
                fresh_path
            );
            assert!(
                flow.steps
                    .iter()
                    .any(|step| step.document == 1 && step.kind == Kind::Parameter)
            );
        });
    }
}
