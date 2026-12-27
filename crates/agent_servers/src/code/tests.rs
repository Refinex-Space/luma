use super::*;
use gpui::TestAppContext;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

pub(super) struct Fixture {
    pub(super) project: Entity<Project>,
    pub(super) buffer: Entity<Buffer>,
    pub(super) other: Entity<Buffer>,
    session: Session,
}

impl Fixture {
    pub(super) async fn new(cx: &mut TestAppContext) -> Result<Self> {
        let fs = crate::e2e_tests::init_test(cx).await;
        let root = std::path::Path::new(util::path!("/orders"));
        fs.insert_tree(root,json!({"main.rs":"fn disk() {}","other.rs":"fn other() {}","notes.txt":"password = test-value","hidden":{"a":""}})).await;
        let project = Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        cx.update(|cx| -> Result<()> {
            let store = project.read(cx).worktree_store();
            let tree = project
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .context("tree")?
                .read(cx)
                .id();
            trusted_worktrees::init(Default::default(), cx);
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            TrustedWorktrees::try_get_global(cx)
                .context("trust")?
                .update(cx, |trusted, cx| {
                    trusted.trust(
                        &store,
                        collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                        cx,
                    )
                });
            Ok(())
        })?;
        let open = |name: &str, cx: &mut TestAppContext| {
            let path = project
                .read_with(cx, |project, cx| {
                    project.find_project_path(root.join(name), cx)
                })
                .expect("fixture path");
            project.update(cx, |project, cx| project.open_buffer(path, cx))
        };
        let buffer = open("main.rs", cx).await?;
        let other = open("other.rs", cx).await?;
        let private = open("notes.txt", cx).await?;
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(3..7, "draft")], None, cx);
        });
        assert!(
            cx.update(|cx| Session::new(&project, &private, 12..16, true, cx))
                .is_err()
        );
        let session = cx.update(|cx| Session::new(&project, &buffer, 3..8, true, cx))?;
        Ok(Self {
            project,
            buffer,
            other,
            session,
        })
    }
    async fn prepare(
        &self,
        action: &str,
        value: Option<&str>,
        cx: &mut TestAppContext,
    ) -> Result<Plan> {
        let reference = (action != "selection").then(|| self.session.0.reference.borrow().clone());
        let request = Request {
            action: action.to_string(),
            reference,
            value: value.map(str::to_owned),
        };
        cx.update(|cx| self.session.prepare(request, cx)).await
    }
    async fn multiple(&self, cx: &mut TestAppContext) -> Result<Plan> {
        let mut plan = self.prepare("replace", Some("fixed"), cx).await?;
        let other =
            cx.read(|cx| Document::capture(self.project.read(cx), &self.other, 3..8, true, cx))?;
        let Operation::Edit(ref mut changes) = plan.operation else {
            bail!("expected edit")
        };
        changes.push(Edit {
            target: other,
            result_range: 3..9,
            edits: vec![(3..8, "target".into())],
        });
        Ok(plan)
    }
}

#[test]
fn strictly_typed_code_requests_never_take_identity_or_shell_arguments() {
    let schema = definition();
    assert_eq!(schema["inputSchema"]["additionalProperties"], false);
    for invalid in [
        json!(null),
        json!({"action":"selection","path":"src"}),
        json!({"action":"git","reference":null}),
        json!({"action":"selection","sessionId":"victim"}),
        json!({"action":"shell"}),
        json!({"action":"selection","value":"test"}),
        json!({"action":"replace","reference":Uuid::new_v4().to_string(),"value":"token = redacted"}),
        json!({"action":"replace","reference":Uuid::new_v4().to_string(),"value":"abc\u{202e}txt"}),
    ] {
        assert!(Request::parse(&invalid).is_err());
    }
    assert!(Request::parse(&json!({"action":"selection"})).is_ok());
    for path in [
        ".env.local",
        "private.pem",
        "settings.db",
        "token.txt",
        ".git/config",
    ] {
        assert!(!shareable_path(
            RelPath::from_unix_str(path).expect("relative")
        ));
    }
}

#[test]
fn manual_file_names_cannot_inject_lines_into_tool_previews() {
    let manual = RelPath::from_unix_str("a\r\nb.txt").expect("manual attachment");
    assert!(shareable_path(manual));
    assert!(!tool_path(manual));
}

#[gpui::test]
async fn isolated_editor_transactions_preserve_the_original_dirty_buffer(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await.expect("fixture");
    let first = fixture
        .prepare("selection", None, cx)
        .await
        .expect("selection");
    let result = cx.update(|cx| first.execute(cx)).await.expect("share");
    assert_eq!(result["data"]["text"], "draft");
    assert_eq!(result["data"]["unsaved"], true);
    let stale = fixture
        .prepare("replace", Some("old"), cx)
        .await
        .expect("preview");
    let plan = fixture.multiple(cx).await.expect("rename");
    cx.update(|cx| plan.execute(cx)).await.expect("apply");
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn fixed() {}"
    );
    assert!(cx.update(|cx| stale.execute(cx)).await.is_err());
    let undo = fixture.prepare("undo", None, cx).await.expect("undo plan");
    cx.update(|cx| undo.execute(cx))
        .await
        .expect("only this transaction");
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn draft() {}"
    );
    assert!(fixture.buffer.read_with(cx, |b, _| b.is_dirty()));
    assert_eq!(
        fixture.other.read_with(cx, |b, _| b.text()),
        "fn other() {}"
    );
}

#[gpui::test]
async fn a_changed_second_file_blocks_the_entire_plan_and_the_entire_undo(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await.expect("fixture");
    let plan = fixture.multiple(cx).await.expect("preview");
    fixture.other.update(cx, |b, cx| {
        b.edit([(3..8, "user1")], None, cx);
    });
    assert!(cx.update(|cx| plan.execute(cx)).await.is_err());
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn draft() {}"
    );
    let plan = fixture.multiple(cx).await.expect("new preview");
    cx.update(|cx| plan.execute(cx)).await.expect("apply");
    let undo = fixture.prepare("undo", None, cx).await.expect("preview");
    fixture.other.update(cx, |b, cx| {
        b.edit([(3..9, "user2")], None, cx);
    });
    assert!(cx.update(|cx| undo.execute(cx)).await.is_err());
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn fixed() {}"
    );
    assert_eq!(
        fixture.other.read_with(cx, |b, _| b.text()),
        "fn user2() {}"
    );
}

#[gpui::test]
async fn nested_transaction_in_second_buffer_cannot_leave_partial_writes(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await.expect("fixture");
    let plan = fixture.multiple(cx).await.expect("preview");
    fixture
        .other
        .update(cx, |b, _| assert!(b.start_transaction().is_some()));
    let result = cx.update(|cx| plan.execute(cx)).await;
    fixture.other.update(cx, |b, cx| {
        b.end_transaction(cx);
    });
    assert!(result.is_err());
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn draft() {}"
    );
    assert_eq!(
        fixture.other.read_with(cx, |b, _| b.text()),
        "fn other() {}"
    );
}

#[gpui::test]
async fn cross_session_reference_replay_revocation_and_read_only_are_rejected(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await.expect("fixture");
    let other = cx
        .update(|cx| Session::new(&fixture.project, &fixture.buffer, 3..8, false, cx))
        .expect("other");
    let request = Request {
        action: "replace".into(),
        value: Some("test".into()),
        reference: Some(fixture.session.0.reference.borrow().clone()),
    };
    assert!(
        cx.update(|cx| other.prepare(request.clone(), cx))
            .await
            .is_err()
    );
    let request = Request {
        reference: Some(other.0.reference.borrow().clone()),
        ..request
    };
    assert!(cx.update(|cx| other.prepare(request, cx)).await.is_err());
    let plan = fixture
        .prepare("replace", Some("forbidden"), cx)
        .await
        .expect("prepared");
    fixture
        .session
        .0
        .revoked
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(cx.update(|cx| plan.execute(cx)).await.is_err());
    assert_eq!(
        fixture.buffer.read_with(cx, |b, _| b.text()),
        "fn draft() {}"
    );
}

#[test]
fn all_routes_probe_every_reference_action() -> Result<()> {
    let checks: Vec<Value> =
        serde_json::from_str(include_str!("../native/fixtures/code-contract.json"))?;
    let mut seen = BTreeSet::from(["selection".to_string()]);
    for mut arguments in checks {
        assert!(Request::parse(&arguments).is_err());
        arguments["reference"] = json!(Uuid::new_v4());
        let request = Request::parse(&arguments)?;
        assert!(seen.insert(request.action));
        arguments["sessionId"] = json!("other");
        assert!(Request::parse(&arguments).is_err());
    }
    assert_eq!(
        seen,
        ACTIONS.iter().map(|action| action.to_string()).collect()
    );
    Ok(())
}

#[gpui::test]
async fn stopped_frame_returns_only_a_location_and_requires_a_live_pause(cx: &mut TestAppContext) {
    use dap::{
        adapters::{DebugAdapterBinary, DebugAdapterName},
        requests::{StackTrace, Threads},
    };
    let fixture = Fixture::new(cx).await.expect("fixture");
    assert!(fixture.prepare("debug", None, cx).await.is_err());
    #[expect(
        clippy::result_large_err,
        reason = "The DAP test client fixes the callback error type to a protocol response."
    )]
    let _subscription = project::debugger::test::intercept_debug_sessions(cx, |client| {
        client.on_request::<Threads, _>(|_, _| {
            Ok(dap::ThreadsResponse {
                threads: vec![dap::Thread {
                    id: 1,
                    name: "private thread".into(),
                }],
            })
        });
        client.on_request::<StackTrace, _>(|_, _| {
            Ok(dap::StackTraceResponse {
                stack_frames: vec![
                    serde_json::from_value(json!({
                        "id":7,"name":"private frame","line":1,"column":1,
                        "source":{"path":util::path!("/orders/main.rs")}
                    }))
                    .expect("test frame"),
                ],
                total_frames: None,
            })
        });
    });
    let store = fixture
        .project
        .read_with(cx, |project, _| project.dap_store());
    let tree = fixture.project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).next().expect("worktree")
    });
    let debugger = store.update(cx, |store, cx| {
        store.new_session(
            None,
            DebugAdapterName("fixture".into()),
            Default::default(),
            None,
            Default::default(),
            cx,
        )
    });
    let binary = DebugAdapterBinary {
        command: Some("fixture".into()),
        arguments: vec![],
        envs: Default::default(),
        cwd: None,
        connection: None,
        request_args: dap::StartDebuggingRequestArguments {
            request: dap::StartDebuggingRequestArgumentsRequest::Launch,
            configuration: json!({}),
        },
    };
    let boot = debugger.update(cx, |debugger, cx| {
        debugger.boot(binary, tree, store.downgrade(), cx)
    });
    cx.run_until_parked();
    let client = debugger.read_with(cx, |debugger, _| {
        debugger.adapter_client().expect("adapter")
    });
    client
        .fake_event(dap::messages::Events::Initialized(Default::default()))
        .await;
    boot.await.expect("debug session");
    client
        .fake_event(dap::messages::Events::Stopped(
            serde_json::from_value(json!({"reason":"pause","threadId":1})).expect("pause"),
        ))
        .await;
    cx.run_until_parked();
    let mut plan = None;
    for _ in 0..4 {
        if let Ok(found) = fixture.prepare("debug", None, cx).await {
            plan = Some(found);
            break;
        }
        cx.run_until_parked();
    }
    let plan = plan.expect("paused frame");
    assert!(!plan.detail.contains("private"));
    let result = cx.update(|cx| plan.execute(cx)).await.expect("approved");
    assert_eq!(result["data"]["variables"], false);
    assert_eq!(result["locations"][1]["path"], "main.rs");
    assert!(!result.to_string().contains("private"));
    let pending = fixture.prepare("debug", None, cx).await.expect("preview");
    debugger
        .update(cx, |debugger, cx| debugger.shutdown(cx))
        .await;
    cx.run_until_parked();
    assert!(cx.update(|cx| pending.execute(cx)).await.is_err());
}

#[test]
fn diagnostic_deltas_require_an_approved_baseline() {
    let mut data = json!({"status":"published","diagnostics":[]});
    assert!(!summary("diagnostics", &data).contains("+0"));
    data["added"] = json!([]);
    data["removed"] = json!(["issue"]);
    assert!(summary("diagnostics", &data).contains("+0  −1"));
}

#[gpui::test]
async fn selection_grant_ends_when_shared_path_becomes_private(cx: &mut TestAppContext) {
    use acp_thread::{AgentConnection, StubAgentConnection};
    let fixture = Fixture::new(cx).await.expect("trusted project");
    let project = &fixture.project;
    let thread = cx
        .update(|cx| {
            Rc::new(StubAgentConnection::new()).new_session(
                project.clone(),
                project.read(cx).default_path_list(cx),
                cx,
            )
        })
        .await
        .expect("isolated thread");
    cx.update(|cx| {
        binding::share(&thread, &fixture.buffer, 3..8, false, cx).expect("explicit share");
        assert!(binding::shared(&thread, cx));
    });
    let update = |pattern: &str, cx: &mut TestAppContext| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |user| {
                user.project.worktree.private_files =
                    Some(serde_json::from_value(json!([pattern])).expect("path filter"));
            })
        });
        cx.run_until_parked();
        cx.read(|cx| binding::shared(&thread, cx))
    };
    assert!(update("**/unrelated.rs", cx));
    assert!(!update("**/main.rs", cx), "hidden source must end sharing");
    assert!(!update("**/unrelated.rs", cx), "grant must not revive");
}
