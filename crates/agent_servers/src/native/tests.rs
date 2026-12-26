use super::{domain::Event, runtime::Update, *};
use serde_json::{Value, json};
use std::{path::Path, process::Command as Process, time::Duration};

fn executor() -> gpui::BackgroundExecutor {
    static EXECUTOR: std::sync::LazyLock<gpui::BackgroundExecutor> =
        std::sync::LazyLock::new(|| {
            gpui::BackgroundExecutor::new(std::sync::Arc::new(gpui::ThreadedDispatcher::new()))
        });
    EXECUTOR.clone()
}

fn launch(scenario: &str) -> Result<launch::Launch> {
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    let mut command = Process::new(which::which("node")?);
    command
        .env_clear()
        .current_dir(&cwd)
        .args(["src/native/fixtures/codex.mjs", scenario]);
    Ok(launch::Launch {
        executor: executor(),
        command,
        cwd,
        executable: None,
        module: None,
    })
}

pub(super) async fn open(
    scenario: &str,
    resume: bool,
    fork: bool,
) -> Result<(runtime::Driver, SessionInfo)> {
    runtime::Driver::open(
        NativeProvider::Codex,
        launch(scenario)?,
        resume.then(|| "thread-1".to_string()),
        fork,
        "1.0".to_string(),
        false,
    )
    .await
}

#[test]
fn namespace_and_login_origin_are_strict() -> Result<()> {
    for provider in NativeProvider::ALL {
        let key = provider.session_key("sess-123")?;
        for other in NativeProvider::ALL {
            assert_eq!(other.decode(&key).is_ok(), provider == other);
        }
        assert!(provider.decode(&acp::SessionId::new("sess-123")).is_err());
        assert!(provider.session_key("../a").is_err());
    }
    for (url, allowed) in [
        ("https://auth.openai.com/oauth/authorize", true),
        ("https://auth.openai.com.invalid", false),
        ("http://auth.openai.com", false),
        ("https://other@auth.openai.com", false),
        ("file:///etc/passwd", false),
    ] {
        assert_eq!(
            codex::login_details(&json!({"type":"chatgpt","loginId":"id","authUrl":url})).is_ok(),
            allowed
        );
    }
    Ok(())
}

#[test]
fn codex_checks_authentication_workspace_provider_and_replay() -> Result<()> {
    smol::block_on(async {
        for scenario in ["logged-out", "api-key", "missing", "reroute", "foreign"] {
            assert!(open(scenario, true, false).await.is_err(), "{scenario}");
        }
        for fork in [true, false] {
            let (driver, info) = open("history", true, fork).await?;
            assert_eq!(info.session_id, if fork { "fork-2" } else { "thread-1" });
            assert!(
                matches!(&info.history[..],[Event::User{text:a,..},Event::Text{text:b,..}] if a=="before" && b=="after")
            );
            drop(driver);
        }
        Ok(())
    })
}

#[test]
fn login_does_not_request_session_capabilities() -> Result<()> {
    smol::block_on(async {
        let mut wire = wire::Wire::spawn(launch("login-only")?)?;
        codex::initialize_login(&mut wire, "test").await?;
        wire.shutdown().await;
        Ok(())
    })
}

#[test]
fn native_resume_keeps_history_model_and_only_supported_effort() -> Result<()> {
    smol::block_on(async {
        for (scenario, fork) in [
            ("restore-valid", false),
            ("restore-valid", true),
            ("restore-missing", false),
            ("restore-invalid", false),
        ] {
            let (_driver, info) = open(scenario, true, fork).await?;
            assert_eq!(info.model.as_deref(), Some("fixture"));
            let valid = scenario == "restore-valid";
            assert_eq!(
                info.effort.as_deref(),
                Some(if valid { "high" } else { "medium" })
            );
            assert_eq!(
                info.history
                    .iter()
                    .any(|event| matches!(event, Event::Extension { .. })),
                !valid
            );
            let config = Config::new(NativeProvider::Codex, info);
            let input = serde_json::to_value(prompt(&config)?)?;
            assert_eq!(input["permissionMode"], "read-only");
            assert_eq!(input["fast"], false);
            assert_eq!(input["model"], "fixture");
            assert_eq!(input["effort"], if valid { "high" } else { "medium" });
        }
        Ok(())
    })
}

#[gpui::test]
async fn native_resume_rejected_turn_keeps_session_and_allows_corrected_input(
    cx: &mut gpui::TestAppContext,
) {
    let (project, dirs, trust) = trusted_fixture_project(cx).await;
    let (driver, info) = open("reject-once", true, false).await.expect("driver");
    let provider = NativeProvider::Codex;
    let connection = Rc::new(Connection {
        provider,
        auth: Vec::new(),
        project: project.downgrade(),
        sessions: RefCell::default(),
        opening: Rc::default(),
        closed: Cell::new(false),
    });
    let id = provider.session_key(&info.session_id).expect("key");
    let thread = cx
        .update(|cx| connection.attach(project, dirs, None, id.clone(), trust, driver, info, cx))
        .expect("attach");
    let rejected = thread
        .update(cx, |thread, cx| thread.send_raw("question", cx))
        .await;
    let error = rejected.expect_err("request rejected").to_string();
    assert!(error.contains("-32600") && !error.contains("unsafe server details"));
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert!(!thread.is_observation_closed());
        assert_eq!(thread.status(), acp_thread::ThreadStatus::Idle);
    });
    let next = thread
        .update(cx, |thread, cx| thread.send_raw("corrected", cx))
        .await;
    assert_eq!(
        next.expect("continued on the same connection")
            .expect("receipt")
            .stop_reason,
        v1::StopReason::EndTurn
    );
    cx.update(|cx| connection.close_session(&id, cx))
        .await
        .expect("close");
}

#[test]
fn capabilities_follow_the_selected_model() -> Result<()> {
    smol::block_on(async {
        let (_driver, info) = open("models", false, false).await?;
        assert_eq!(info.models.len(), 2);
        let config = Config::new(NativeProvider::Codex, info);
        let image = acp::ContentBlock::Image(acp::ImageContent::new("AQ==", "image/png"));
        let modes = |id: &'static str| acp::SessionConfigOptionValue::id(id);
        let toggle = |id: &'static str, value| config.set(id, value);
        toggle("effort", modes("high"))?;
        toggle("fast", acp::SessionConfigOptionValue::boolean(true))?;
        let input =
            serde_json::to_value(Input::from_blocks(std::slice::from_ref(&image), &config)?)?;
        let params = codex::turn_params("a", input, None)?;
        assert_eq!(params["input"][0]["url"], "data:image/png;base64,AQ==");
        assert_eq!(params["effort"], "high");
        assert_eq!(params["serviceTier"], "fast");
        assert_eq!(params["sandboxPolicy"]["type"], "readOnly");
        toggle("model", modes("text"))?;
        assert!(toggle("effort", modes("high")).is_err());
        assert!(toggle("fast", acp::SessionConfigOptionValue::boolean(true)).is_err());
        assert!(toggle("sandbox", modes("danger-full-access")).is_err());
        assert!(Input::from_blocks(&[image], &config).is_err());
        // The permissions picker is session-local. No sandbox option can
        // be restored silently from saved model picker settings.
        assert!(toggle("sandbox", modes("workspace-write")).is_err());
        let options = config.config_options();
        assert_eq!(options.len(), 1);
        assert_eq!(
            options.first().expect("model option").config_id.0.as_ref(),
            "model"
        );
        Ok(())
    })
}

fn prompt(config: &Config) -> Result<Input> {
    Input::from_blocks(
        &[acp::ContentBlock::Text(acp::TextContent::new("question"))],
        config,
    )
}

#[test]
fn codex_sampling_requires_a_known_experimental_version() {
    for version in ["0.164.0", "0.177.3"] {
        assert!(codex::supports_sample(version));
    }
    for version in [
        "unknown",
        "0.163.9",
        "1.164.0",
        "0.164",
        "0.164.0-beta",
        "0.164.x",
        "0.164.1.0",
    ] {
        assert!(!codex::supports_sample(version));
    }
}

#[test]
fn codex_sampling_is_private_single_use_and_does_not_hold_up_the_next_turn() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            for scenario in [
                "sample-success",
                "sample-legacy",
                "sample-no-text",
                "sample-wrong",
                "sample-old",
                "sample-account",
                "sample-failed",
                "sample-limited",
                "sample-unsupported",
                "sample-cancel",
                "sample-next",
            ] {
                let (driver, info) = open(scenario, false, false).await?;
                let journal = driver.journal.clone();
                let config = Config::new(NativeProvider::Codex, info);
                assert_eq!(config.supports("thread/sample"), scenario != "sample-old");
                let (commands, receiver) = async_channel::bounded(8);
                let (updates, incoming) = async_channel::bounded(8);
                let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
                let submit = async || {
                    let (reply, receipt) = oneshot::channel();
                    commands
                        .send(Command::Prompt {
                            input: prompt(&config)?,
                            reply,
                        })
                        .await?;
                    anyhow::Ok(receipt)
                };
                let sample = async || {
                    let (reply, response) = oneshot::channel();
                    commands
                        .send(Command::Sample {
                            prompt: "fixture instruction".into(),
                            effort: "low".into(),
                            reply,
                        })
                        .await?;
                    anyhow::Ok(response)
                };
                assert!(sample().await?.await.is_err(), "no sample during replay");
                let first = submit().await?;
                if scenario == "sample-limited" {
                    assert!(matches!(incoming.recv().await?, Update::Quota(_)));
                }
                let Update::Settled(reply, result) = incoming.recv().await? else {
                    anyhow::bail!("Unexpected main turn event for {scenario}")
                };
                assert!(reply.send(result).is_ok());
                assert_eq!(first.await?.is_err(), scenario == "sample-failed");
                let prediction = sample().await?;
                let next = if matches!(scenario, "sample-cancel" | "sample-next") {
                    assert!(matches!(incoming.recv().await?, Update::Quota(_)));
                    if scenario == "sample-cancel" {
                        drop(prediction);
                        assert!(matches!(incoming.recv().await?, Update::Quota(_)));
                        submit().await?
                    } else {
                        let next = submit().await?;
                        assert!(matches!(incoming.recv().await?, Update::Quota(_)));
                        assert!(prediction.await.is_err());
                        next
                    }
                } else {
                    if matches!(
                        scenario,
                        "sample-success" | "sample-legacy" | "sample-no-text"
                    ) {
                        let result = prediction.await?;
                        assert_eq!(
                            result.text.as_deref(),
                            (scenario != "sample-no-text").then_some("prediction-only response")
                        );
                        let usage = result
                            .usage
                            .ok_or_else(|| anyhow!("missing sample usage"))?;
                        assert_eq!(
                            (
                                usage.input_tokens,
                                usage.cache_read_input_tokens,
                                usage.output_tokens,
                                usage.total_tokens()
                            ),
                            (12, 30, 8, 50)
                        );
                    } else {
                        assert!(prediction.await.is_err(), "{scenario}");
                    }
                    assert!(
                        sample().await?.await.is_err(),
                        "do not retry a sampling request"
                    );
                    submit().await?
                };
                let Update::Settled(reply, result) = incoming.recv().await? else {
                    anyhow::bail!("Prediction leaked into main turn for {scenario}")
                };
                assert!(reply.send(result).is_ok());
                assert_eq!(next.await??, v1::StopReason::EndTurn);
                assert!(
                    !journal
                        .snapshot()
                        .iter()
                        .any(|entry| entry.payload.to_string().contains("prediction-only"))
                );
                commands.close();
                worker.await?;
            }
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(10)).await;
            Err(anyhow!("Codex sample stalled the original thread"))
        },
    ))
}

async fn exercise(scenario: &str) -> Result<()> {
    let (driver, info) = open(scenario, false, false).await?;
    let journal = driver.journal.clone();
    let config = Config::new(NativeProvider::Codex, info);
    let (commands, receiver) = async_channel::bounded(16);
    let (updates, incoming) = async_channel::bounded(16);
    let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
    let (reply, done) = oneshot::channel();
    commands
        .send(Command::Prompt {
            input: prompt(&config)?,
            reply,
        })
        .await?;
    let mut text = String::new();
    let mut kinds = Vec::new();
    let mut requests = 0;
    let mut steered = false;
    let mut usage = false;
    let mut compacted = false;
    let mut command_output = String::new();
    while let Ok(update) = incoming.recv().await {
        match update {
            Update::Event(Event::Text { text: delta, .. }) => {
                text.push_str(&delta);
                if text == "before and after" && scenario == "interrupt" {
                    let (reply, _receipt) = oneshot::channel();
                    commands
                        .send(Command::Steer {
                            input: prompt(&config)?,
                            content: Vec::new(),
                            reply,
                        })
                        .await?;
                }
            }
            Update::Steered(_, _) => {
                steered = true;
                commands.send(Command::Interrupt).await?;
            }
            Update::Ask(ticket, _) => {
                requests += 1;
                commands
                    .send(Command::Answer {
                        ticket,
                        answer: Value::Bool(requests == 1),
                    })
                    .await?;
                commands
                    .send(Command::Answer {
                        ticket,
                        answer: Value::Bool(false),
                    })
                    .await?;
            }
            Update::Event(Event::ToolDelta { text, .. }) => command_output.push_str(&text),
            Update::Event(Event::Tool { kind, .. }) => kinds.push(kind),
            Update::Event(Event::Usage {
                used: 42,
                total: Some(8192),
                ..
            }) => usage = true,
            Update::Event(Event::Compaction { .. }) => compacted = true,
            Update::Settled(reply, result) => {
                assert!(reply.send(result).is_ok());
                break;
            }
            _ => {}
        }
    }
    drop(commands);
    let success = done.await?.map(|stop| stop == v1::StopReason::EndTurn);
    if scenario == "happy" {
        assert!(success?);
        assert_eq!(text, "before and after");
        assert_eq!(requests, 2);
        assert!(usage && compacted);
        assert_eq!(command_output, "ok");
        assert_eq!(kinds, ["execute", "execute", "edit", "other", "other"]);
        let recent = journal.snapshot();
        assert!(
            recent
                .windows(2)
                .all(|pair| pair[0].sequence + 1 == pair[1].sequence)
        );
        assert!(
            recent
                .iter()
                .any(|event| event.payload["params"]["custom"] == "retained"
                    && event.payload["params"].get("authorization").is_none())
        );
    } else if scenario == "interrupt" {
        assert!(steered && !success?);
    } else {
        assert!(success.is_err());
    }
    let exited = worker.await;
    assert_eq!(
        exited.is_ok(),
        matches!(scenario, "happy" | "interrupt" | "failed")
    );
    Ok(())
}

#[test]
fn isolated_turns_stream_approve_steer_interrupt_and_fail_closed() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            futures::try_join!(
                exercise("happy"),
                exercise("interrupt"),
                exercise("failed"),
                exercise("malformed"),
                exercise("disconnect"),
                exercise("switch"),
                exercise("changed")
            )?;
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(12)).await;
            Err(anyhow!("Native protocol test timed out"))
        },
    ))
}

#[gpui::test]
async fn workspace_trust_is_required_and_revocable(cx: &mut gpui::TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let fs = crate::e2e_tests::init_test(cx).await;
    let root = util::path!("/root");
    fs.insert_tree(root, json!({"a.txt":"hello"})).await;
    let project = Project::test(fs, [root.as_ref()], cx).await;
    let dirs = PathList::new(&[root]);
    let store = project.read_with(cx, |project, _| project.worktree_store());
    let tree = store.read_with(cx, |store, cx| {
        store.worktrees().next().expect("worktree").read(cx).id()
    });
    let trusted = cx.update(|cx| {
        if cx.try_global::<TrustedWorktrees>().is_some() {
            cx.remove_global::<TrustedWorktrees>();
        }
        assert!(launch::Trust::new(&project, &dirs, cx).is_err());
        trusted_worktrees::init(Default::default(), cx);
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx).expect("trust store")
    });
    assert!(
        cx.update(|cx| launch::Trust::new(&project, &dirs, cx))
            .is_err()
    );
    trusted.update(cx, |trust, cx| {
        trust.trust(&store, HashSet::from_iter([PathTrust::Worktree(tree)]), cx)
    });
    let lease = cx
        .update(|cx| launch::Trust::new(&project, &dirs, cx))
        .expect("trusted project");
    assert!(!lease.revoked.is_closed());
    trusted.update(cx, |trust, cx| trust.clear_trusted_paths(cx));
    assert!(lease.revoked.is_closed());
    assert!(cx.update(|cx| lease.check(cx)).is_err());
}

#[test]
fn claude_suggestions_follow_settlement_without_entering_the_event_journal() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let source = r#"
                async function createDriver({promptSuggestions}) {
                    if (!promptSuggestions) throw Error("Missing session opt-in");
                    let previous;
                    return {
                        sessionId:"native",version:"1",capabilities:["promptSuggestions"],
                        async prompt(_, suggest) {
                            previous?.("stale prediction");
                            if (previous) setImmediate(() => suggest("delayed prediction"));
                            else suggest("buffered prediction");
                            previous = suggest;
                            return "completed";
                        },
                        async close() {}
                    };
                }
            "#;
            let mut server = launch("unused")?;
            let mut command = Process::new(which::which("node")?);
            command
                .env_clear()
                .current_dir(&server.cwd)
                .args(["--input-type=module", "--eval"])
                .arg(format!("{source}\n{}", include_str!("host.mjs")));
            server.command = command;
            let (driver, info) = runtime::Driver::open(
                NativeProvider::Claude,
                server,
                None,
                false,
                "1".into(),
                true,
            )
            .await?;
            let journal = driver.journal.clone();
            let config = Config::new(NativeProvider::Claude, info);
            let (commands, receiver) = async_channel::bounded(8);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            for expected in ["buffered prediction", "delayed prediction"] {
                let (reply, response) = oneshot::channel();
                let mut input = prompt(&config)?;
                input.prompt_suggestions = Some(true);
                commands.send(Command::Prompt { input, reply }).await?;
                let Update::Settled(reply, result) = incoming.recv().await? else {
                    anyhow::bail!("Unexpected prediction before completion")
                };
                assert!(reply.send(result).is_ok());
                assert_eq!(response.await??, v1::StopReason::EndTurn);
                assert!(
                    matches!(incoming.recv().await?, Update::Suggestion(text) if text == expected)
                );
            }
            assert!(
                !journal
                    .snapshot()
                    .iter()
                    .any(|entry| entry.payload.to_string().contains("prediction"))
            );
            commands.close();
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(5)).await;
            Err(anyhow!("SDK suggestion test timed out"))
        },
    ))
}

#[test]
fn sdk_host_keeps_native_metadata_and_rejects_late_decisions() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let source = r#"
            async function createDriver({approve,emit}) {
                return {
                    sessionId:"native",version:"1",capabilities:["approval","steer","resume"],
                    history:[{type:"user",text:"saved"}],
                    async prompt() {
                        const allowed=await approve({id:"same",title:"Write",detail:"test"});
                        emit({type:"text",text:allowed?"allowed":"denied",turnId:"original",raw:{extension:123}});
                        return "completed";
                    },
                    async steer() { throw new Error("declined") },
                    async close() {}
                }
            }
        "#;
            let mut server = launch("unused")?;
            let mut command = Process::new(which::which("node")?);
            command
                .env_clear()
                .current_dir(&server.cwd)
                .args(["--input-type=module", "--eval"])
                .arg(format!("{source}\n{}", include_str!("host.mjs")));
            server.command = command;
            let (driver, info) = runtime::Driver::open(
                NativeProvider::Claude,
                server,
                Some("native".into()),
                false,
                "1".into(),
                false,
            )
            .await?;
            assert!(matches!(&info.history[..],[Event::User{text,..}] if text=="saved"));
            let journal = driver.journal.clone();
            let config = Config::new(NativeProvider::Claude, info);
            let (commands, receiver) = async_channel::bounded(16);
            let (updates, incoming) = async_channel::bounded(16);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            for allowed in [true, false] {
                let (reply, done) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        input: prompt(&config)?,
                        reply,
                    })
                    .await?;
                let Update::Ask(ticket, _) = incoming.recv().await? else {
                    anyhow::bail!("Missing approval")
                };
                let (steer, _receipt) = oneshot::channel();
                commands
                    .send(Command::Steer {
                        input: prompt(&config)?,
                        content: Vec::new(),
                        reply: steer,
                    })
                    .await?;
                assert!(matches!(incoming.recv().await?, Update::Rejected(..)));
                commands
                    .send(Command::Answer {
                        ticket: ticket - 1,
                        answer: Value::Bool(!allowed),
                    })
                    .await?;
                commands
                    .send(Command::Answer {
                        ticket,
                        answer: Value::Bool(allowed),
                    })
                    .await?;
                let Update::Event(Event::Text { text, .. }) = incoming.recv().await? else {
                    anyhow::bail!("Pending approval was lost")
                };
                assert_eq!(text, if allowed { "allowed" } else { "denied" });
                let Update::Settled(reply, result) = incoming.recv().await? else {
                    anyhow::bail!("Missing completion")
                };
                assert!(reply.send(result).is_ok());
                assert_eq!(done.await??, v1::StopReason::EndTurn);
            }
            assert!(
                journal
                    .snapshot()
                    .iter()
                    .any(
                        |event| event.payload["params"]["nativeTurnId"] == "original"
                            && event.payload["params"]["raw"]["extension"] == 123
                    )
            );
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(10)).await;
            Err(anyhow!("SDK host test timed out"))
        },
    ))
}

#[test]
fn extension_data_is_bounded_and_authentication_fields_are_removed() {
    let log = domain::Journal::new(NativeProvider::OpenCode, "native".into());
    for index in 0..555 {
        log.record(
            Some("turn"),
            &json!({"nested":[{"request":index,"refreshToken":"removed","api_key":"removed"}]}),
        );
    }
    let events = log.snapshot();
    assert_eq!(events.len(), 512);
    assert_eq!(
        events.last().expect("latest").payload["nested"][0],
        json!({"request":554})
    );
}

#[test]
fn image_bytes_do_not_enter_the_diagnostic_window() {
    let log = domain::Journal::new(NativeProvider::Codex, "pictures".into());
    for frame in [
        json!({"type":"userMessage","content":[{"type":"image","url":"data:image/png;base64,sensitive"}]}),
        json!({"type":"imageGeneration","id":"img","result":"sensitive"}),
        json!({"type":"mcpToolCall","result":{"content":[{"type":"image","data":"sensitive"}]}}),
        json!({"type":"dynamicToolCall","contentItems":[{"type":"inputImage","imageUrl":"sensitive"}]}),
    ] {
        log.record(Some("test"), &frame);
    }
    let events = log.snapshot();
    assert_eq!(events.len(), 4);
    for event in events {
        assert!(!event.payload.to_string().contains("sensitive"));
        assert!(event.payload["type"].is_string());
    }
}

#[test]
fn codex_fast_mode_recognizes_the_priority_tier() {
    let item = json!({"id":"test","serviceTiers":[{"id":"priority"}]});
    assert!(codex::model(item).expect("model").fast);
}

#[test]
fn native_skills_come_from_the_provider_and_compaction_waits_for_completion() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let (driver, info) = open("commands", false, false).await?;
            let config = Config::new(NativeProvider::Codex, info);
            let commands = config.commands();
            assert!(commands.iter().any(|command| command.name() == "review"));
            assert!(!commands.iter().any(|command| command.name() == "hidden"));
            let input = |text: &str| {
                Input::from_blocks(
                    &[acp::ContentBlock::Text(acp::TextContent::new(text))],
                    &config,
                )
            };
            assert!(input("/compact extra").is_err());
            let params = codex::turn_params(
                "thread",
                serde_json::to_value(input("/review changes")?)?,
                None,
            )?;
            assert_eq!(params["input"][1]["type"], "skill");
            assert_eq!(params["input"][1]["name"], "review");
            assert_eq!(params["input"][0]["text"], "$review changes");
            let (commands, receiver) = async_channel::bounded(4);
            let (updates, incoming) = async_channel::bounded(4);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    input: input("/compact")?,
                    reply,
                })
                .await?;
            assert!(matches!(
                incoming.recv().await?,
                Update::Event(Event::Compaction { .. })
            ));
            assert!(matches!(
                incoming.recv().await?,
                Update::Settled(_, Ok(v1::StopReason::EndTurn))
            ));
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(8)).await;
            Err(anyhow!("Native compaction timed out"))
        },
    ))
}

#[test]
fn steering_cannot_starve_forms_approvals_or_interrupts() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let source = r#"
            async function createDriver({ask,approve,emit}) {
                let settle;
                let sequence = 0;
                return {
                    sessionId: "native", version: "1", capabilities: ["questions","approval","steer","interrupt"],
                    async prompt() {
                        sequence++;
                        return new Promise(resolve => {
                            settle = resolve;
                            emit({type:"text", text:"ready"});
                        });
                    },
                    async steer() {
                        if (sequence === 2) return new Promise(() => {});
                        const question = {
                            id:"repeated", message:"Choose", schema:{
                                type:"object", properties:{lang:{type:"string",oneOf:[{const:"rust",title:"Rust"}],"x-luma-custom":true}},
                                required:["lang"]
                            }
                        };
                        const bad = await ask({...question,schema:{type:"object",properties:{},required:["missing"]}});
                        if (bad.action !== "cancel") throw Error("malformed form must be isolated");
                        const answers = await Promise.all([ask(question), approve({id:"repeated",title:"Write",detail:"Test"})]);
                        if (answers[0].action !== "accept" || answers[0].content.lang !== "other" || answers[1] !== false) {
                            throw Error("form must not approve");
                        }
                        setImmediate(() => settle("completed"));
                    },
                    async interrupt() { settle("interrupted"); },
                    async close() {}
                };
            }
            "#;
            let mut server = launch("unused")?;
            let mut command = Process::new(which::which("node")?);
            command
                .env_clear()
                .current_dir(&server.cwd)
                .args(["--input-type=module", "--eval"])
                .arg(format!("{source}\n{}", include_str!("host.mjs")));
            server.command = command;
            let (driver, info) = runtime::Driver::open(
                NativeProvider::Claude,
                server,
                None,
                false,
                "1".into(),
                false,
            )
            .await?;
            let journal = driver.journal.clone();
            let config = Config::new(NativeProvider::Claude, info);
            let (commands, receiver) = async_channel::bounded(16);
            let (updates, incoming) = async_channel::bounded(16);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            for stop in [false, true, false] {
                let (reply, _done) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        input: prompt(&config)?,
                        reply,
                    })
                    .await?;
                assert!(matches!(
                    incoming.recv().await?,
                    Update::Event(Event::Text { .. })
                ));
                let (reply, _receipt) = oneshot::channel();
                commands
                    .send(Command::Steer {
                        input: prompt(&config)?,
                        content: vec![],
                        reply,
                    })
                    .await?;
                if stop {
                    commands.send(Command::Interrupt).await?;
                    assert!(matches!(incoming.recv().await?, Update::Rejected(..)));
                    assert!(matches!(
                        incoming.recv().await?,
                        Update::Settled(_, Ok(v1::StopReason::Cancelled))
                    ));
                    continue;
                }
                let mut answered = 0;
                loop {
                    match incoming.recv().await? {
                        Update::Ask(ticket, question) => {
                            let answer = match question {
                                runtime::Question::Permission { .. } => Value::Bool(false),
                                runtime::Question::Form { schema, .. } => {
                                    assert!(schema.properties.contains_key("lang"));
                                    json!({"action":"accept","content":{"lang":"other"}})
                                }
                            };
                            commands.send(Command::Answer { ticket, answer }).await?;
                            answered += 1;
                        }
                        Update::Event(Event::Extension { .. }) | Update::Withdraw(_) => {}
                        Update::Steered(..) => break,
                        _ => anyhow::bail!("Steering did not wait for the two requests"),
                    }
                }
                assert_eq!(answered, 2);
                assert!(matches!(
                    incoming.recv().await?,
                    Update::Settled(_, Ok(v1::StopReason::EndTurn))
                ));
            }
            assert!(
                !journal
                    .snapshot()
                    .iter()
                    .any(|entry| entry.payload.to_string().contains("other"))
            );
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(5)).await;
            Err(anyhow!("Control RPC blocked form or interruption"))
        },
    ))
}

#[test]
fn switching_to_default_effort_sends_the_declared_level() -> Result<()> {
    smol::block_on(async {
        let (_driver, info) = open("defaults", false, false).await?;
        let config = Config::new(NativeProvider::Codex, info);
        let select = |name: &'static str, value: &'static str| {
            config.set(name, acp::SessionConfigOptionValue::id(value))
        };
        let effort = || -> Result<Value> {
            Ok(codex::turn_params("thread",serde_json::to_value(prompt(&config)?)?,None)?["effort"].clone())
        };
        select("effort", "high")?;
        assert_eq!(effort()?, "high");
        select("effort", "provider-default")?;
        assert_eq!(effort()?, "medium");
        select("model", "text")?;
        assert_eq!(effort()?, "low");
        Ok(())
    })
}

#[test]
fn revised_codex_items_replace_the_draft_and_update_file_approval_targets() -> Result<()> {
    let mut projection = codex::Projection::default();
    let pending = json!({"item":{"id":"patch","type":"fileChange","changes":[{"path":"before","diff":"-old"}]}});
    projection.notification("item/started", &pending)?;
    let updated = json!({"itemId":"patch","changes":[{"path":"after","diff":"+new"}]});
    let patch = projection.notification("item/fileChange/patchUpdated", &updated)?;
    assert!(matches!(patch, Some(Event::Tool{path:Some(path),..}) if path=="after"));
    assert_eq!(
        projection.patches.get("patch").map(String::as_str),
        Some("after\n+new")
    );
    projection.notification(
        "item/agentMessage/delta",
        &json!({"itemId":"answer","delta":"early"}),
    )?;
    let corrected = projection.notification(
        "item/completed",
        &json!({"item":{"type":"agentMessage","id":"answer","text":"revised"}}),
    )?;
    assert!(
        corrected.is_some(),
        "a corrected final snapshot must reach the UI"
    );
    Ok(())
}

pub(super) async fn trusted_fixture_project(
    cx: &mut gpui::TestAppContext,
) -> (Entity<Project>, PathList, launch::Trust) {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let fs = crate::e2e_tests::init_test(cx).await;
    let root = util::path!("/project");
    fs.insert_tree(root, json!({"main.rs":""})).await;
    let project = Project::test(fs, [root.as_ref()], cx).await;
    let dirs = PathList::new(&[root]);
    let trust = cx.update(|cx| {
        let store = project.read(cx).worktree_store();
        let tree = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .id();
        trusted_worktrees::init(Default::default(), cx);
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx)
            .expect("store")
            .update(cx, |trusted, cx| {
                trusted.trust(&store, HashSet::from_iter([PathTrust::Worktree(tree)]), cx)
            });
        launch::Trust::new(&project, &dirs, cx).expect("lease")
    });
    (project, dirs, trust)
}

#[gpui::test]
async fn close_drains_the_owned_host_and_corrections_replace_keyed_text(
    cx: &mut gpui::TestAppContext,
) {
    let (project, dirs, trust) = trusted_fixture_project(cx).await;
    let dir = tempfile::tempdir().expect("temp");
    let marker = dir.path().join("closed");
    let script = r#"
        import {writeFileSync} from 'node:fs';
        async function createDriver() {
            return {
                version:'fixture',sessionId:'one',capabilities:['approval','interrupt'],
                async close() { writeFileSync('closed','clean'); }
            };
        }
    "#;
    let mut fixture = launch("unused").expect("fixture");
    let mut command = Process::new(which::which("node").expect("node"));
    command
        .env_clear()
        .current_dir(dir.path())
        .args(["--input-type=module", "--eval"])
        .arg(format!("{script}\n{}", include_str!("host.mjs")));
    fixture.command = command;
    let (driver, info) = runtime::Driver::open(
        NativeProvider::Claude,
        fixture,
        None,
        false,
        "test".into(),
        false,
    )
    .await
    .expect("open fixture");
    let connection = Rc::new(Connection {
        provider: NativeProvider::Claude,
        auth: Vec::new(),
        project: project.downgrade(),
        sessions: RefCell::default(),
        opening: Rc::default(),
        closed: Cell::new(false),
    });
    let id = NativeProvider::Claude.session_key("one").expect("id");
    let thread = cx
        .update(|cx| connection.attach(project, dirs, None, id.clone(), trust, driver, info, cx))
        .expect("attach");
    cx.update(|cx| assert_eq!(NativeProvider::Claude.status(cx).connected, 1));
    thread.update(cx, |thread, cx| {
        Event::Text {
            id: Some("msg".into()),
            text: "draft".into(),
        }
        .apply(thread, cx)
        .expect("delta");
        Event::Snapshot {
            id: "msg".into(),
            text: "final".into(),
            thought: false,
        }
        .apply(thread, cx)
        .expect("snapshot");
        assert_eq!(thread.entries().len(), 1);
        let transcript = thread.to_markdown(cx);
        assert!(
            transcript.contains("final") && !transcript.contains("draft"),
            "{transcript}"
        );
    });
    cx.update(|cx| connection.close_session(&id, cx))
        .await
        .expect("close");
    cx.update(|cx| assert_eq!(NativeProvider::Claude.status(cx).connected, 0));
    assert_eq!(
        std::fs::read_to_string(marker)
            .expect("SDK host should have finished closing before release"),
        "clean"
    );
}

#[test]
fn forms_do_not_solicit_passwords_through_field_descriptions() {
    for prompt in ["Enter your password", "请填写验证码", "Provide an API key"] {
        let request = json!({"mode":"form","message":"Code","serverName":"native",
            "requestedSchema":{"type":"object","properties":{"value":{"type":"string","description":prompt}}}});
        assert!(super::interaction::question("mcpServer/elicitation/request", &request).is_err());
    }
}

#[test]
fn changed_patch_invalidates_the_old_permission_ticket_before_reply() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let (driver, info) = open("patch", false, false).await?;
            let config = Config::new(NativeProvider::Codex, info);
            let (commands, receiver) = async_channel::bounded(8);
            let (updates, incoming) = async_channel::bounded(16);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    input: prompt(&config)?,
                    reply,
                })
                .await?;
            let mut previous = None;
            let mut withdrawn = false;
            let mut answered = false;
            while let Ok(update) = incoming.recv().await {
                match update {
                    Update::Ask(ticket, runtime::Question::Permission { detail, .. })
                        if previous.is_none() =>
                    {
                        assert!(detail.contains("+old"));
                        previous = Some(ticket);
                    }
                    Update::Withdraw(ticket) => {
                        assert_eq!(previous, Some(ticket));
                        withdrawn = true;
                        commands
                            .send(Command::Answer {
                                ticket,
                                answer: Value::Bool(true),
                            })
                            .await?;
                    }
                    Update::Ask(ticket, runtime::Question::Permission { detail, .. }) => {
                        assert!(
                            withdrawn
                                && Some(ticket) != previous
                                && detail.contains("+new")
                                && !detail.contains("+old")
                        );
                        commands
                            .send(Command::Answer {
                                ticket,
                                answer: Value::Bool(false),
                            })
                            .await?;
                        answered = true;
                    }
                    Update::Settled(_, result) => {
                        assert_eq!(result?, v1::StopReason::EndTurn);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(answered);
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(6)).await;
            Err(anyhow!("Patch request did not settle"))
        },
    ))
}

#[test]
fn codex_recovers_missing_completion_and_keeps_an_active_followup() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            for scenario in ["settle", "active"] {
                let (driver, info) = open(scenario, false, false).await?;
                let config = Config::new(NativeProvider::Codex, info);
                let (commands, receiver) = async_channel::bounded(8);
                let (updates, incoming) = async_channel::bounded(16);
                let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
                for index in 0..if scenario == "settle" { 3 } else { 1 } {
                    let (reply, done) = oneshot::channel();
                    let input = Input::from_blocks(
                        &[
                            acp::ContentBlock::Image(acp::ImageContent::new("AQ==", "image/png")),
                            acp::ContentBlock::Text(acp::TextContent::new("question")),
                        ],
                        &config,
                    )?;
                    commands.send(Command::Prompt { input, reply }).await?;
                    let mut text = String::new();
                    let mut phases = Vec::new();
                    let mut plan_changed = false;
                    let mut saw_quota = false;
                    loop {
                        match incoming.recv().await? {
                            Update::Progress(progress) => phases.push(progress),
                            Update::Plan(plan) => {
                                assert_eq!(plan.as_deref(), Some("pro"));
                                plan_changed = true;
                            }
                            Update::Quota(quota) => {
                                assert_eq!(
                                    quota.plan.as_deref(),
                                    Some(if index == 0 { "plus" } else { "pro" })
                                );
                                assert_eq!(
                                    quota.windows.len(),
                                    1,
                                    "do not retain another plan's quota"
                                );
                                saw_quota = true;
                            }
                            Update::Event(Event::Text { text: delta, .. }) => text.push_str(&delta),
                            Update::Settled(response, result) => {
                                assert!(response.send(result).is_ok());
                                break;
                            }
                            Update::Ask(..) | Update::Rejected(..) => {
                                anyhow::bail!("unexpected request")
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(plan_changed, index == 1);
                    assert_eq!(saw_quota, scenario == "settle");
                    let mut expected = vec![Some(acp_thread::TurnProgress::Finalizing)];
                    if scenario == "active" {
                        expected.extend([
                            Some(acp_thread::TurnProgress::RunningHook),
                            Some(acp_thread::TurnProgress::Finalizing),
                            Some(acp_thread::TurnProgress::Reconnecting),
                            None,
                        ]);
                    }
                    assert_eq!(phases, expected);
                    assert_eq!(
                        text,
                        if scenario == "settle" {
                            "done"
                        } else {
                            "donecontinued"
                        }
                    );
                    match index {
                        0 => assert_eq!(done.await??, v1::StopReason::EndTurn),
                        1 => assert_eq!(done.await??, v1::StopReason::Cancelled),
                        _ => assert!(done.await?.is_err()),
                    }
                }
                commands.close();
                worker.await?;
            }
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(10)).await;
            Err(anyhow!("Native final answer never settled"))
        },
    ))
}

#[test]
fn codex_quota_keeps_distinct_windows_and_ignores_other_buckets() {
    let mut limits = codex::RateLimits::default();
    let first = limits.update(&json!({"limitId":"codex","primary":{"windowDurationMins":300,"usedPercent":26,"resetsAt":123}})).expect("first update");
    assert_eq!(first.len(), 1);
    assert!(
        limits
            .update(&json!({"limitId":"another","primary":{"usedPercent":60}}))
            .is_none()
    );
    let updated = limits
        .update(&json!({"secondary":{"windowDurationMins":10080,"usedPercent":42}}))
        .expect("second update");
    let values = updated
        .iter()
        .map(|window| {
            (
                window.duration_seconds,
                window.used_percent,
                window.resets_at,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        values,
        [(Some(18000), 26., Some(123)), (Some(604800), 42., None)]
    );
    for invalid in [
        json!({"primary":{"usedPercent":110}}),
        json!({"primary":{"usedPercent":-5}}),
        json!({"secondary":null}),
    ] {
        assert!(limits.update(&invalid).is_none());
    }
}

#[test]
fn stalled_status_probe_does_not_tear_down_the_native_turn() -> Result<()> {
    smol::block_on(async {
        let mut wire = wire::Wire::spawn(launch("slow-read")?)?;
        codex::initialize(&mut wire, "test").await?;
        let mut watch = codex::CompletionWatch::default();
        watch.poll(&mut wire, "thread-1").await?;
        // Drive the deadline path directly without waiting for a wall-clock timeout.
        watch.poll(&mut wire, "thread-1").await?;
        assert!(watch.deadline().is_some());
        assert!(codex::account(&mut wire).await.is_ok());
        wire.shutdown().await;
        Ok(())
    })
}

#[gpui::test]
async fn native_stop_waits_for_interrupt_before_followup(cx: &mut gpui::TestAppContext) {
    let (project, dirs, trust) = trusted_fixture_project(cx).await;
    let (driver, info) = open("delayed-stop", false, false).await.expect("driver");
    let provider = NativeProvider::Codex;
    let connection = Rc::new(Connection {
        provider,
        auth: Vec::new(),
        project: project.downgrade(),
        sessions: RefCell::default(),
        opening: Rc::default(),
        closed: Cell::new(false),
    });
    let id = provider.session_key(&info.session_id).expect("key");
    let thread = cx
        .update(|cx| connection.attach(project, dirs, None, id.clone(), trust, driver, info, cx))
        .expect("attach");
    let first = thread.update(cx, |thread, cx| thread.send_raw("question", cx));
    cx.run_until_parked();
    let stop = thread.update(cx, |thread, cx| thread.cancel(cx));
    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Generating
    );
    let second = thread.update(cx, |thread, cx| thread.send_raw("followup", cx));
    stop.await.expect("interrupt");
    assert_eq!(
        first
            .await
            .expect("first turn")
            .expect("receipt")
            .stop_reason,
        v1::StopReason::Cancelled
    );
    assert_eq!(
        second
            .await
            .expect("followup")
            .expect("receipt")
            .stop_reason,
        v1::StopReason::EndTurn
    );
    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Idle
    );
    assert_eq!(
        thread.read_with(cx, |thread, _| thread.turn_progress()),
        None
    );
    cx.update(|cx| connection.close_session(&id, cx))
        .await
        .expect("close");
}

#[cfg(all(target_os = "macos", feature = "e2e"))]
mod codex_hooks;

#[cfg(unix)]
fn mask_child_signal(command: &mut Process) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: Only the child mask changes. This reproduces a dispatch queue
    // worker without altering signals for other threads in the test process.
    unsafe {
        command.pre_exec(|| {
            let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            if libc::sigemptyset(mask.as_mut_ptr()) != 0
                || libc::sigaddset(mask.as_mut_ptr(), libc::SIGCHLD) != 0
                || libc::sigprocmask(libc::SIG_BLOCK, mask.as_ptr(), std::ptr::null_mut()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(unix)]
#[test]
fn native_runtime_can_receive_child_exit_notifications() -> Result<()> {
    const MARKER: &str = "LUMA_TEST_HOOK_SIGNAL_MASK";
    if std::env::var_os(MARKER).is_some() {
        let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: pthread_sigmask initializes the output set on success.
        let blocked = unsafe {
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), mask.as_mut_ptr()),
                0
            );
            libc::sigismember(mask.as_ptr(), libc::SIGCHLD)
        };
        std::fs::write("mask", blocked.to_string())?;
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let mut fixture = launch("unused")?;
    let mut command = Process::new(std::env::current_exe()?);
    command
        .current_dir(dir.path())
        .env_clear()
        .env(MARKER, "1")
        .args([
            "--exact",
            "native::tests::native_runtime_can_receive_child_exit_notifications",
        ]);
    mask_child_signal(&mut command);
    fixture.command = command;
    smol::block_on(wire::Wire::spawn(fixture)?.shutdown());
    assert_eq!(std::fs::read_to_string(dir.path().join("mask"))?, "0");
    Ok(())
}

#[gpui::test]
async fn codex_replay_retains_image_blocks_and_never_prints_the_payload(
    cx: &mut gpui::TestAppContext,
) {
    let (project, dirs, trust) = trusted_fixture_project(cx).await;
    let (driver, mut info) = open("images", true, false).await.expect("history");
    let history = std::mem::take(&mut info.history);
    let provider = NativeProvider::Codex;
    let connection = Rc::new(Connection {
        provider,
        auth: Vec::new(),
        project: project.downgrade(),
        sessions: RefCell::default(),
        opening: Rc::default(),
        closed: Cell::new(false),
    });
    let id = provider.session_key(&info.session_id).expect("session");
    let thread = cx
        .update(|cx| connection.attach(project, dirs, None, id.clone(), trust, driver, info, cx))
        .expect("attach");
    thread.update(cx, |thread, cx| {
        for event in history {
            event.apply(thread, cx).expect("project history");
        }
        let message = thread
            .entries()
            .first()
            .and_then(|entry| entry.user_message())
            .expect("user");
        let mut blocks = message.content.blocks();
        assert!(blocks.next().and_then(|block| block.image()).is_some());
        assert_eq!(
            blocks.next().and_then(|block| block.text_content(cx)),
            Some("before")
        );
        let assistant_images = thread
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                acp_thread::AgentThreadEntry::AssistantMessage(message) => Some(message),
                _ => None,
            })
            .flat_map(|message| message.chunks.iter())
            .filter_map(|chunk| match chunk {
                acp_thread::AssistantMessageChunk::Message { block, .. } => Some(block),
                _ => None,
            })
            .flat_map(|block| block.blocks())
            .filter(|block| block.image().is_some())
            .count();
        assert_eq!(assistant_images, 1);
        let markdown = thread.to_markdown(cx);
        assert!(markdown.contains("rendered"));
        assert!(!markdown.contains("iVBORw0KGgo") && !markdown.contains("[Attachment]"));
    });
    cx.update(|cx| connection.close_session(&id, cx))
        .await
        .expect("close");
}

#[test]
fn codex_image_view_is_a_single_read_per_item_even_when_replayed() -> Result<()> {
    let mut projection = codex::Projection::default();
    let item = json!({"item":{"type":"imageView","id":"view-1","path":"/private/hidden.png"}});
    for (method, expected) in [("item/started", "running"), ("item/completed", "completed")] {
        let event = projection.notification(method, &item)?;
        assert!(
            matches!(event, Some(Event::Tool { id, title, kind, status, path:None, output:None, .. })
            if id=="view-1" && title==ui::t("Inspect image") && kind=="read" && status==expected)
        );
    }
    assert!(projection.notification("item/completed", &item)?.is_none());
    let failed = projection.notification(
        "item/completed",
        &json!({"item":{
            "type":"imageView","id":"view-2","status":"failed"
        }}),
    )?;
    assert!(matches!(failed, Some(Event::Tool { status,.. }) if status=="failed"));
    smol::block_on(async {
        let (driver, info) = open("view-history", true, false).await?;
        assert!(matches!(&info.history[..], [Event::User {..},
            Event::Tool{kind, status, path:None, ..}, Event::Text{..}]
            if kind=="read" && status=="completed"));
        driver.shutdown().await;
        Ok(())
    })
}

#[test]
fn codex_reads_image_history_in_order_across_pages() -> Result<()> {
    smol::block_on(async {
        let (driver, info) = open("paged-media", true, false).await?;
        assert!(matches!(&info.history[..],
            [Event::Message{user:true,content,..},Event::Text{text,..}]
                if matches!(&content.0[..],[acp::ContentBlock::Image(_)]) && text=="next"));
        driver.shutdown().await;
        Ok(())
    })
}

#[test]
fn order_replay_distinguishes_declared_reads_from_mixed_commands() -> Result<()> {
    for (actions, expected) in [
        (
            json!([{"type":"read","path":"Order.java","command":"cat Order.java"}]),
            "read",
        ),
        (
            json!([{"type":"read","path":"Order.java"},{"type":"unknown","command":"make"}]),
            "execute",
        ),
        (json!([]), "execute"),
    ] {
        let mut projection = codex::Projection::default();
        let frame = json!({"item":{"id":"read","type":"commandExecution","command":"cat Order.java",
            "commandActions":actions}});
        for method in ["item/started", "item/completed"] {
            let event = projection.notification(method, &frame)?;
            assert!(matches!(event, Some(Event::Tool {kind, ..}) if kind==expected));
        }
    }
    Ok(())
}

async fn order_replay_thread(cx: &mut gpui::TestAppContext) -> Entity<AcpThread> {
    let (project, dirs, _trust) = trusted_fixture_project(cx).await;
    let connection = Rc::new(acp_thread::StubAgentConnection::new());
    cx.update(|cx| connection.new_session(project, dirs, cx))
        .await
        .expect("isolated session")
}

#[gpui::test]
async fn order_replay_keeps_one_patch_and_both_file_targets(cx: &mut gpui::TestAppContext) {
    let thread = order_replay_thread(cx).await;
    let mut projection = codex::Projection::default();
    let started = json!({"item":{
        "type":"fileChange","id":"patch","changes":[{"path":"obsolete","diff":"-a"}]
    }});
    let revised = json!({"itemId":"patch","changes":[
        {"path":"Order.java","diff":"+1"},{"path":"Test.java","diff":"+2"}
    ]});
    thread.update(cx, |thread, cx| {
        for (method, frame) in [
            ("item/started", started),
            ("item/fileChange/patchUpdated", revised),
        ] {
            projection
                .notification(method, &frame)
                .expect("event")
                .expect("patch")
                .apply(thread, cx)
                .expect("project patch");
        }
        let (_, tool) = thread.tool_call(&"patch".into()).expect("one patch");
        assert_eq!(thread.entries().len(), 1);
        let targets = tool
            .locations
            .iter()
            .map(|location| location.path.as_path())
            .collect::<Vec<_>>();
        assert_eq!(targets, [Path::new("Order.java"), Path::new("Test.java")]);
        assert_eq!(
            projection.patches.get("patch").map(String::as_str),
            Some("Order.java\n+1\nTest.java\n+2")
        );
    });
}

#[gpui::test]
async fn order_replay_replaces_the_current_plan_without_stacking_notices(
    cx: &mut gpui::TestAppContext,
) {
    let thread = order_replay_thread(cx).await;
    let mut projection = codex::Projection::default();
    thread.update(cx, |thread, cx| {
        for status in ["inProgress", "completed"] {
            let frame = json!({"turnId":"order","plan":[{"step":"Run tests","status":status}]});
            projection
                .notification("turn/plan/updated", &frame)
                .expect("event")
                .expect("plan")
                .apply(thread, cx)
                .expect("project plan");
            let plan = thread.plan().expect("visible plan");
            assert_eq!(plan.entries().len(), 1);
            assert_eq!(plan.stats().completed, u32::from(status == "completed"));
            assert!(thread.notices().is_empty());
        }
    });
}

#[gpui::test]
async fn order_replay_keeps_extra_targets_relative_to_the_session_root(
    cx: &mut gpui::TestAppContext,
) {
    let thread = order_replay_thread(cx).await;
    let mut projection = codex::Projection::default();
    let root = Path::new(util::path!("/project"));
    let frame = json!({"item":{"id":"patch","type":"fileChange","changes":[
        {"path":"main.rs","diff":"a"},
        {"path":root.join("src/Order.java"),"diff":"b"},
        {"path":root,"diff":"c"},
        {"path":"../outside","diff":"d"},
        {"path":util::path!("/other/Order.java"),"diff":"e"}
    ]}});
    thread.update(cx, |thread, cx| {
        projection
            .notification("item/completed", &frame)
            .expect("completed")
            .expect("patch")
            .apply(thread, cx)
            .expect("project patch");
        let (_, tool) = thread.tool_call(&"patch".into()).expect("one patch");
        assert_eq!(tool.locations.len(), 2);
        assert_eq!(
            tool.locations
                .last()
                .map(|location| location.path.as_path()),
            Some(Path::new("src/Order.java"))
        );
    });
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        let (_, tool) = thread.tool_call(&"patch".into()).expect("resolved patch");
        assert_eq!(tool.resolved_locations.len(), 2);
        assert!(tool.resolved_locations.iter().all(Option::is_none));
    });
}
