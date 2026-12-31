use super::*;
use futures::channel::oneshot;
use parking_lot::Mutex;

type Traffic = Arc<Mutex<Vec<Value>>>;

fn observe_documents(server: &lsp::FakeLanguageServer, traffic: &Traffic) {
    let traffic = traffic.clone();
    server
        .server
        .on_io(move |kind, message| {
            if matches!(kind, lsp::IoKind::StdOut) {
                let message: Value = serde_json::from_str(message).expect("server input");
                if message["method"].as_str().is_some_and(|method| {
                    method.starts_with("textDocument/") || method == "$/cancelRequest"
                }) {
                    traffic.lock().push(message);
                }
            }
        })
        .detach();
}

fn documents(traffic: &Traffic, method: &str) -> Vec<String> {
    traffic
        .lock()
        .iter()
        .filter(|message| message["method"] == method)
        .map(|message| {
            message["params"]["textDocument"]["uri"]
                .as_str()
                .expect("document URI")
                .to_owned()
        })
        .collect()
}

fn query_sources(
    project: &Entity<Project>,
    source: &Entity<Buffer>,
    cx: &mut TestAppContext,
) -> Task<Result<value_flow::ValueTrace>> {
    project.update(cx, |owner, cx| {
        let buffer = source.read(cx);
        let position = buffer.text().rfind("value").expect("return value");
        owner.trace_values(
            source.clone(),
            buffer.anchor_after(position),
            language::value_flow::Direction::Sources,
            cx,
        )
    })
}

struct PendingDefinition {
    task: Task<Result<value_flow::ValueTrace>>,
    reply: oneshot::Sender<Value>,
    request_id: i64,
}

impl PendingDefinition {
    async fn start(
        fixture: &Fixture,
        call: &lsp::Location,
        traffic: &Traffic,
        cx: &mut TestAppContext,
    ) -> Self {
        let (started, requested) = oneshot::channel();
        let (reply, response) = oneshot::channel();
        let mut pending = Some((started, response));
        fixture
            .server
            .set_request_handler::<RawDefinition, _, _>(move |params, _| {
                let (started, response) = pending.take().expect("one pending definition");
                started.send(params).expect("waiting for request");
                async move { Ok(response.await?) }
            });
        let task = query_sources(&fixture.project, &fixture.source, cx);
        let request = requested.await.expect("definition reached the server");
        assert_eq!(request["textDocument"]["uri"], call.uri.as_str());
        assert_eq!(request["position"], json!(call.range.start));
        let request_id = traffic
            .lock()
            .iter()
            .rfind(|message| message["method"] == RawDefinition::METHOD)
            .and_then(|message| message["id"].as_i64())
            .expect("definition request id");
        Self {
            task,
            reply,
            request_id,
        }
    }

    async fn release(self, traffic: &Traffic) {
        // FakeLanguageServer drops the response future on $/cancelRequest.
        // Complete the delayed lookup independently and verify that exact request was cancelled.
        let late = json!(function_location(IMPORT_TARGET, TS_IMPL, "total"));
        assert_eq!(self.reply.send(late.clone()), Err(late));
        let error = self.task.await.err().expect("old query must fail");
        assert_eq!(error.to_string(), stale());
        let messages = traffic.lock();
        let cancelled = messages
            .iter()
            .find(|message| message["method"] == "$/cancelRequest")
            .expect("cancellation reached the server");
        assert_eq!(cancelled["params"]["id"], self.request_id);
    }
}

fn assert_export(
    fixture: &Fixture,
    result: &value_flow::ValueTrace,
    target: &str,
    cx: &TestAppContext,
) {
    cx.read(|cx| {
        let (trace, buffers) = result.checked(&fixture.project, cx).expect("current");
        assert_eq!(buffers.len(), 2, "{trace:?}");
        let selected = buffers.get(1).expect("export").read(cx);
        assert_eq!(
            selected.file().expect("export file").path().as_unix_str(),
            target
        );
        assert!(
            trace.steps.iter().any(|step| step.document == 1
                && step.kind == language::value_flow::Kind::Parameter
                && TS_IMPL.get(step.range.clone()) == Some("input")),
            "{trace:?}"
        );
    });
}

const CALLER: &str = "packages/app/src/view.ts";
// Equal widths keep the file, call expression and both UTF-16 positions identical.
const STATIC_IMPORT: &str = "import * as math from '@store/math/cost'; ";
const REQUIRE_IMPORT: &str = "import math = require('@store/math/cost');";

async fn conditional_session(cx: &mut TestAppContext) -> (Fixture, Traffic, lsp::Location) {
    use lsp::notification::DidOpenTextDocument;
    let source = LEGACY.replacen(REQUIRE_IMPORT, STATIC_IMPORT, 1);
    let call = function_location(CALLER, &source, "total");
    let mut app: Value = serde_json::from_str(NPM_APP).expect("npm manifest");
    let marker = "echo invoked > luma-c4-script-ran";
    app["scripts"] = json!({"preinstall":marker,"postinstall":marker,"build":marker});
    let mut fixture = Fixture::at(
        true,
        true,
        &[
            ("package.json", NPM_ROOT),
            ("tsconfig.json", PRESERVE),
            ("packages/app/package.json", &app.to_string()),
            ("packages/math/package.json", ENTRIES),
            (CALLER, &source),
            (IMPORT_TARGET, TS_IMPL),
            (LEGACY_TARGET, TS_IMPL),
        ],
        CALLER,
        false,
        cx,
    )
    .await;
    let opened = fixture
        .server
        .receive_notification::<DidOpenTextDocument>()
        .await;
    assert_eq!(opened.text_document.uri, call.uri);
    assert_eq!(opened.text_document.text, source);
    assert_eq!(opened.text_document.version, 0);
    let traffic = Traffic::default();
    observe_documents(&fixture.server, &traffic);
    mock_module_locations(
        &fixture,
        call.clone(),
        function_location(IMPORT_TARGET, TS_IMPL, "total"),
    );
    (fixture, traffic, call)
}

#[gpui::test]
async fn npm_workspace_requeries_an_unsaved_import_before_releasing_the_old_definition(
    cx: &mut TestAppContext,
) {
    use fs::Fs as _;
    let (fixture, traffic, call) = conditional_session(cx).await;
    let pending = PendingDefinition::start(&fixture, &call, &traffic, cx).await;
    fixture.source.update(cx, |source, cx| {
        source.edit([(0..STATIC_IMPORT.len(), REQUIRE_IMPORT)], None, cx)
    });
    cx.run_until_parked();
    fixture.source.read_with(cx, |source, _| {
        assert!(source.is_dirty());
        assert_eq!(source.text(), LEGACY);
    });
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    let saved = fs
        .load(&Path::new(path!("/trace")).join(CALLER))
        .await
        .expect("on-disk caller");
    assert_eq!(saved, LEGACY.replacen(REQUIRE_IMPORT, STATIC_IMPORT, 1));
    assert_eq!(call, function_location(CALLER, LEGACY, "total"));
    mock_module_locations(
        &fixture,
        call,
        function_location(LEGACY_TARGET, TS_IMPL, "total"),
    );
    let current = module_sources(&fixture, LEGACY, cx).await;
    assert_export(&fixture, &current, LEGACY_TARGET, cx);
    pending.release(&traffic).await;
    cx.run_until_parked();
    assert_export(&fixture, &current, LEGACY_TARGET, cx);
    assert_eq!(
        documents(&traffic, "textDocument/didOpen"),
        [uri(LEGACY_TARGET)]
    );
    assert_eq!(documents(&traffic, "textDocument/didChange"), [uri(CALLER)]);
    assert_eq!(
        documents(&traffic, RawDefinition::METHOD),
        [uri(CALLER), uri(CALLER)]
    );
    let messages = traffic.lock();
    let change = messages
        .iter()
        .find(|message| message["method"] == "textDocument/didChange")
        .expect("unsaved import was synchronized");
    assert_eq!(change["params"]["textDocument"]["version"], 1);
    fixture.project.read_with(cx, |owner, cx| {
        let path = owner
            .find_project_path(&Path::new(path!("/trace")).join(IMPORT_TARGET), cx)
            .expect("previous target");
        assert!(owner.get_open_buffer(&path, cx).is_none());
    });
}

async fn assert_restricted(
    project: &Entity<Project>,
    source: &Entity<Buffer>,
    cx: &mut TestAppContext,
) {
    let error = query_sources(project, source, cx)
        .await
        .err()
        .expect("untrusted query");
    assert_eq!(error.to_string(), restricted());
}

#[gpui::test]
async fn npm_workspace_revokes_an_in_flight_lookup_then_changes_the_selected_service(
    cx: &mut TestAppContext,
) {
    let (mut fixture, first, call) = conditional_session(cx).await;
    let original = fixture.server.server.server_id();
    let second = Traffic::default();
    let mut replacements = fixture.project.read_with(cx, |owner, cx| {
        let capabilities = owner
            .lsp_store()
            .read(cx)
            .language_server_for_id(original)
            .expect("selected server")
            .capabilities();
        owner.languages().register_fake_lsp(
            "TypeScript",
            FakeLspAdapter {
                name: "alternate-server",
                opt_in_languages: [LanguageName::new_static("TypeScript")]
                    .into_iter()
                    .collect(),
                capabilities,
                initializer: Some(Box::new({
                    let second = second.clone();
                    move |server| observe_documents(server, &second)
                })),
                ..Default::default()
            },
        )
    });
    let root = Path::new(path!("/untrusted"));
    let other_fs = FakeFs::new(cx.executor());
    other_fs.insert_tree(root, json!({"view.ts":LEGACY})).await;
    let other = Project::test_with_worktree_trust(other_fs.clone(), [root], cx).await;
    let mut blocked_servers = other.read_with(cx, |owner, cx| {
        owner.languages().add(
            fixture
                .source
                .read(cx)
                .language()
                .expect("TypeScript")
                .clone(),
        );
        ["origin-server", "alternate-server"].map(|name| {
            owner.languages().register_fake_lsp(
                "TypeScript",
                FakeLspAdapter {
                    name,
                    ..Default::default()
                },
            )
        })
    });
    let (blocked, _registration) = other
        .update(cx, |owner, cx| {
            owner.open_local_buffer_with_lsp(root.join("view.ts"), cx)
        })
        .await
        .expect("untrusted source");
    cx.run_until_parked();
    assert_restricted(&other, &blocked, cx).await;
    assert!(
        blocked_servers
            .iter_mut()
            .all(|servers| servers.next().now_or_never().is_none())
    );
    assert!(replacements.next().now_or_never().is_none());

    let previous = query_sources(&fixture.project, &fixture.source, cx)
        .await
        .expect("first service");
    assert_export(&fixture, &previous, IMPORT_TARGET, cx);
    let pending = PendingDefinition::start(&fixture, &call, &first, cx).await;
    let (store, tree, trust) = cx.read(|cx| {
        let owner = fixture.project.read(cx);
        let tree = fixture
            .source
            .read(cx)
            .file()
            .expect("caller")
            .worktree_id(cx);
        (
            owner.worktree_store(),
            tree,
            TrustedWorktrees::try_get_global(cx).expect("trust"),
        )
    });
    let paths = || [PathTrust::Worktree(tree)].into_iter().collect();
    trust.update(cx, |trust, cx| {
        trust.restrict(store.downgrade(), paths(), cx)
    });
    cx.run_until_parked();
    assert!(!cx.read(|cx| previous.current(&fixture.project, cx)));
    assert_eq!(
        documents(&first, "textDocument/didOpen"),
        [uri(IMPORT_TARGET)]
    );
    assert_eq!(
        documents(&first, "textDocument/didClose"),
        [uri(IMPORT_TARGET)]
    );
    assert_eq!(
        documents(&first, RawDefinition::METHOD),
        [uri(CALLER), uri(CALLER)]
    );
    let after_revoke = first.lock().clone();
    assert_restricted(&fixture.project, &fixture.source, cx).await;
    pending.release(&first).await;
    cx.run_until_parked();
    assert_eq!(*first.lock(), after_revoke);
    assert!(second.lock().is_empty());
    assert!(replacements.next().now_or_never().is_none());

    trust.update(cx, |trust, cx| trust.trust(&store, paths(), cx));
    cx.run_until_parked();
    assert!(!cx.read(|cx| previous.current(&fixture.project, cx)));
    assert_eq!(*first.lock(), after_revoke);
    assert!(replacements.next().now_or_never().is_none());
    cx.update_global::<SettingsStore, _>(|settings, cx| {
        settings
            .set_user_settings(
                r#"{"languages":{"TypeScript":{"language_servers":["alternate-server"]}}}"#,
                cx,
            )
            .expect("select alternate server");
    });
    cx.run_until_parked();
    fixture.server = replacements
        .next()
        .now_or_never()
        .flatten()
        .expect("alternate server");
    let selected = fixture.server.server.server_id();
    assert_ne!(original, selected);
    assert_eq!(documents(&second, "textDocument/didOpen"), [uri(CALLER)]);
    let after_switch = first.lock().clone();
    mock_module_locations(
        &fixture,
        call,
        function_location(IMPORT_TARGET, TS_IMPL, "total"),
    );
    let fresh = query_sources(&fixture.project, &fixture.source, cx)
        .await
        .expect("second service");
    assert_restricted(&other, &blocked, cx).await;
    cx.run_until_parked();
    assert_export(&fixture, &fresh, IMPORT_TARGET, cx);
    assert!(!cx.read(|cx| previous.current(&fixture.project, cx)));
    assert_eq!(*first.lock(), after_switch);
    assert_eq!(
        documents(&first, "textDocument/didOpen"),
        [uri(IMPORT_TARGET)]
    );
    assert_eq!(
        documents(&first, RawDefinition::METHOD),
        [uri(CALLER), uri(CALLER)]
    );
    assert_eq!(
        documents(&second, "textDocument/didOpen"),
        [uri(CALLER), uri(IMPORT_TARGET)]
    );
    assert_eq!(documents(&second, RawDefinition::METHOD), [uri(CALLER)]);
    assert!(
        blocked_servers
            .iter_mut()
            .all(|servers| servers.next().now_or_never().is_none())
    );
    assert!(replacements.next().now_or_never().is_none());
    let fs = fixture
        .project
        .read_with(cx, |owner, _| owner.fs().as_fake());
    for filesystem in [fs, other_fs] {
        assert!(
            filesystem
                .files()
                .iter()
                .all(|path| !path.ends_with("luma-c4-script-ran"))
        );
    }
}
