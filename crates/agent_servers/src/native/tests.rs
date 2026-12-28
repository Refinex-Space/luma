use super::{domain::Event, runtime::Update, *};
use serde_json::{Value, json};
use std::{path::Path, process::Command as Process, time::Duration};

pub(super) fn executor() -> gpui::BackgroundExecutor {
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
        for scenario in [
            "logged-out",
            "missing",
            "reroute",
            "foreign",
            "foreign-account",
            "api-key",
        ] {
            assert!(open(scenario, true, false).await.is_err(), "{scenario}");
        }
        open("api-key", false, false).await?;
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
fn windows_codex_uses_the_same_directory_for_skills_and_thread_history() -> Result<()> {
    smol::block_on(async {
        for (canonical, reported, resume, fork) in [
            (
                r"\\?\C:\工作区\My Project",
                r"C:\工作区\My Project",
                false,
                false,
            ),
            (r"\\?\D:\dev\agent", r"D:\dev\agent", true, false),
            (
                r"\\?\UNC\host\share\project",
                r"\\host\share\project",
                true,
                true,
            ),
        ] {
            let mut launch = launch("windows-cwd")?;
            launch.cwd = canonical.into();
            launch.command.arg(reported);
            let (_driver, info) = runtime::Driver::open(
                NativeProvider::Codex,
                launch,
                resume.then(|| "thread-1".to_owned()),
                fork,
                "1.0".to_owned(),
                false,
            )
            .await?;
            assert_eq!(info.session_id, if fork { "fork-2" } else { "thread-1" });
            assert!(info.commands.iter().any(|command| command.name == "review"));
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
            assert!(input.get("serviceTier").is_none());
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
        toggle("speed", modes("tier:fast"))?;
        let input =
            serde_json::to_value(Input::from_blocks(std::slice::from_ref(&image), &config)?)?;
        let params = codex::turn_params("a", input, None)?;
        assert_eq!(params["input"][0]["url"], "data:image/png;base64,AQ==");
        assert_eq!(params["effort"], "high");
        assert_eq!(params["serviceTier"], "fast");
        assert_eq!(params["sandboxPolicy"]["type"], "readOnly");
        toggle("model", modes("text"))?;
        assert!(toggle("effort", modes("high")).is_err());
        assert!(toggle("speed", modes("tier:fast")).is_err());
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
                            submission: 1,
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
                assert!(matches!(
                    incoming.recv().await?,
                    Update::Configuration(super::catalog::ConfigurationEvent::Accepted)
                ));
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
                assert!(matches!(
                    incoming.recv().await?,
                    Update::Configuration(super::catalog::ConfigurationEvent::Accepted)
                ));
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
            submission: 1,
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
                            submission: 1,
                            input: prompt(&config)?,
                            content: Vec::new(),
                            reply,
                        })
                        .await?;
                }
            }
            Update::Steered(_, _) => {
                steered = true;
                commands.send(Command::Interrupt(1)).await?;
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
                .any(|event| event.payload["method"] == "extension/future"
                    && event.payload.get("params").is_none())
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
                commands
                    .send(Command::Prompt {
                        submission: 1,
                        input,
                        reply,
                    })
                    .await?;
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
fn sdk_host_keeps_only_event_classes_and_rejects_late_decisions() -> Result<()> {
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
            assert!(
                matches!(&info.history[..],[Event::User{text,id:Some(key)}] if text=="saved" && !key.is_empty())
            );
            let journal = driver.journal.clone();
            let config = Config::new(NativeProvider::Claude, info);
            let (commands, receiver) = async_channel::bounded(16);
            let (updates, incoming) = async_channel::bounded(16);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            for allowed in [true, false] {
                let (reply, done) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        submission: 1,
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
                        submission: 1,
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
                    .any(|event| event.payload["type"] == "text"
                        && event.payload.get("params").is_none()
                        && event.turn_id.is_some())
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
            &json!({"method":"event","params":{"type":"tool","text":"private prompt","path":"private path","output":"private output","nested":[{"request":index,"refreshToken":"removed","api_key":"removed"}]}}),
        );
    }
    let events = log.snapshot();
    assert_eq!(events.len(), 512);
    let last = events.last().expect("latest");
    assert_eq!(last.sequence, 555);
    assert_eq!(
        last.payload.as_ref(),
        &json!({"method":"event","type":"tool"})
    );
    let mut nested =
        json!({"nested":[{"request":554,"refreshToken":"removed","api_key":"removed"}]});
    domain::redact(&mut nested);
    assert_eq!(nested["nested"][0], json!({"request":554}));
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
                    submission: 1,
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
                        submission: 1,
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
                        submission: 1,
                        input: prompt(&config)?,
                        content: vec![],
                        reply,
                    })
                    .await?;
                if stop {
                    commands.send(Command::Interrupt(1)).await?;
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
                    submission: 1,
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
                    commands
                        .send(Command::Prompt {
                            submission: 1,
                            input,
                            reply,
                        })
                        .await?;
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

#[test]
fn early_stop_and_slow_ui_cannot_cancel_the_next_submission() -> Result<()> {
    use crate::session::{Execution, RequestKind};
    smol::block_on(smol::future::or(
        async {
            for scenario in ["early-stop", "slow-ui"] {
                let (driver, info) = open(scenario, false, false).await?;
                let reader = driver.reader().context("facts")?;
                let config = Config::new(NativeProvider::Codex, info);
                let (commands, receiver) = async_channel::bounded(4);
                let (updates, incoming) = async_channel::bounded(1);
                let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
                let (reply, _receipt) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        submission: 11,
                        input: prompt(&config)?,
                        reply,
                    })
                    .await?;
                if scenario == "slow-ui" {
                    // Do not poll the GPUI receiver. The queue is full before the first text delta.
                    while !reader.with(|state| {
                        state
                            .pending
                            .values()
                            .any(|request| request.kind == RequestKind::Question)
                    }) {
                        executor().timer(Duration::from_millis(5)).await;
                    }
                }
                commands.send(Command::Interrupt(11)).await?;
                commands.send(Command::Interrupt(11)).await?;
                while !reader.with(|state| {
                    state
                        .turns
                        .last()
                        .is_some_and(|turn| turn.state == Execution::Cancelled)
                }) {
                    executor().timer(Duration::from_millis(5)).await;
                }
                assert!(reader.with(|state| state.pending.is_empty()));
                loop {
                    if let Update::Settled(_, outcome) = incoming.recv().await? {
                        assert_eq!(outcome?, v1::StopReason::Cancelled);
                        break;
                    }
                }
                if scenario == "early-stop" {
                    let (reply, _receipt) = oneshot::channel();
                    commands
                        .send(Command::Prompt {
                            submission: 12,
                            input: prompt(&config)?,
                            reply,
                        })
                        .await?;
                    commands.send(Command::Interrupt(11)).await?;
                    loop {
                        if let Update::Settled(_, outcome) = incoming.recv().await? {
                            assert_eq!(outcome?, v1::StopReason::EndTurn);
                            break;
                        }
                    }
                }
                drop(commands);
                worker.await?;
            }
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(8)).await;
            anyhow::bail!("control path blocked behind UI")
        },
    ))
}

#[test]
fn move_only_patch_revision_invalidates_the_old_approval() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let (driver, info) = open("move", false, false).await?;
            let config = Config::new(NativeProvider::Codex, info);
            let (commands, receiver) = async_channel::bounded(8);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    submission: 1,
                    input: prompt(&config)?,
                    reply,
                })
                .await?;
            let mut old = None;
            let mut reviewed = false;
            loop {
                match incoming.recv().await? {
                    Update::Ask(ticket, runtime::Question::Permission { detail, .. })
                        if old.is_none() =>
                    {
                        assert!(detail.contains("old.java"));
                        old = Some(ticket);
                    }
                    Update::Withdraw(ticket) => {
                        assert_eq!(old, Some(ticket));
                        commands
                            .send(Command::Answer {
                                ticket,
                                answer: json!(true),
                            })
                            .await?;
                    }
                    Update::Ask(ticket, runtime::Question::Permission { detail, .. }) => {
                        assert_ne!(old, Some(ticket));
                        assert!(detail.contains("new.java"));
                        reviewed = true;
                        commands
                            .send(Command::Answer {
                                ticket,
                                answer: json!(false),
                            })
                            .await?;
                    }
                    Update::Settled(_, result) => {
                        assert_eq!(result?, v1::StopReason::EndTurn);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(reviewed);
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(6)).await;
            anyhow::bail!("replacement ticket timed out")
        },
    ))
}

#[test]
fn native_reducer_keeps_plans_public_summaries_and_tool_identity() -> Result<()> {
    use crate::session::{Content, MessageKind, ToolKind, ToolState};
    let mut projection = codex::Projection::default();
    let frames = [
        (
            "item/reasoning/textDelta",
            json!({"itemId":"internal","delta":"hidden"}),
        ),
        (
            "item/reasoning/summaryTextDelta",
            json!({"itemId":"thought","delta":"visible"}),
        ),
        (
            "item/completed",
            json!({"item":{"id":"thought","type":"reasoning","summary":["visible"],"content":["hidden"]}}),
        ),
        ("item/plan/delta", json!({"itemId":"plan","delta":"old"})),
        (
            "item/completed",
            json!({"item":{"id":"plan","type":"plan","text":"new"}}),
        ),
        (
            "item/commandExecution/outputDelta",
            json!({"itemId":"cmd","delta":"before header"}),
        ),
        (
            "item/started",
            json!({"item":{"id":"cmd","type":"commandExecution","command":"mvn test","cwd":"root"}}),
        ),
        (
            "item/completed",
            json!({"item":{"id":"cmd","type":"commandExecution","command":"mvn test","cwd":"root","exitCode":1,"durationMs":123}}),
        ),
        (
            "item/mcpToolCall/progress",
            json!({"itemId":"mcp","message":"working"}),
        ),
        (
            "item/completed",
            json!({"item":{"id":"mcp","type":"mcpToolCall","server":"demo","tool":"check","arguments":{"project":"one"}}}),
        ),
        (
            "item/completed",
            json!({"item":{"id":"child","type":"collabAgentToolCall","tool":"spawnAgent","receiverThreadIds":["child-a"],"agentsStates":{"child-a":{"status":"running"}}}}),
        ),
        (
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"last":{"totalTokens":20,"cachedInputTokens":4},"total":{"totalTokens":100}}}),
        ),
    ];
    for (name, params) in frames {
        projection.notification(name, &params)?;
    }
    projection.core.reader().with(|state|{
        let turn=state.turns.last().expect("turn");
        assert!(!turn.items.contains_key("internal"));
        let content=|id:&str| &turn.items.get(id).expect("item").content;
        assert!(matches!(content("thought"),Content::Text{kind:MessageKind::PublicSummary,text} if text=="visible"));
        assert!(matches!(content("plan"),Content::Text{kind:MessageKind::Plan,text} if text=="new"));
        assert!(matches!(content("cmd"),Content::Tool(tool) if tool.output.as_deref()==Some("before header") && tool.exit_code==Some(1)&&tool.duration_ms==Some(123)&&tool.status==ToolState::Failed));
        assert!(matches!(content("mcp"),Content::Tool(tool) if matches!(&tool.kind,ToolKind::Mcp{server,..} if server=="demo")));
        assert!(matches!(content("child"),Content::Tool(tool) if matches!(&tool.kind,ToolKind::Subagent{children,..} if children==&[("child-a".into(),"running".into())])));
        let usage=turn.usage.as_ref().expect("usage");
        assert_eq!((usage.last.cached,usage.overall.total),(Some(4),Some(100)));
    });
    Ok(())
}

#[test]
fn withdrawn_before_start_receipt_never_reopens_a_request() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let (driver, info) = open("early-resolved", false, false).await?;
            let config = Config::new(NativeProvider::Codex, info);
            let (commands, receiver) = async_channel::bounded(4);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    submission: 1,
                    input: prompt(&config)?,
                    reply,
                })
                .await?;
            loop {
                match incoming.recv().await? {
                    Update::Configuration(_) => {}
                    Update::Settled(_, result) => {
                        assert_eq!(result?, v1::StopReason::EndTurn);
                        break;
                    }
                    _ => anyhow::bail!("withdrawn request propagated to the UI"),
                }
            }
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(6)).await;
            anyhow::bail!("start timed out")
        },
    ))
}

#[test]
fn reconnect_pages_history_without_resubmitting_or_replaying_approval() -> Result<()> {
    use crate::session::{Execution, Origin};
    smol::block_on(smol::future::or(
        async {
            let directory = tempfile::tempdir()?;
            let marker = directory.path().join("effects");
            let open = |resume: bool| -> Result<_> {
                let mut launch = launch("recover-write")?;
                launch.command.arg(&marker);
                Ok(runtime::Driver::open(
                    NativeProvider::Codex,
                    launch,
                    resume.then(|| "thread-1".to_string()),
                    false,
                    "1".into(),
                    false,
                ))
            };
            let (driver, info) = open(false)?.await?;
            let previous = driver.reader().context("writer")?;
            let config = Config::new(NativeProvider::Codex, info);
            let (commands, receiver) = async_channel::bounded(8);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    submission: 1,
                    input: prompt(&config)?,
                    reply,
                })
                .await?;
            let mut approval = false;
            while let Ok(update) = incoming.recv().await {
                match update {
                    Update::Ask(..) => approval = true,
                    Update::Settled(_, result) => assert!(result.is_err()),
                    _ => {}
                }
            }
            assert!(approval && worker.await.is_err());
            let instance = previous.with(|state| {
                assert!(state.pending.is_empty());
                assert_eq!(state.execution(), Some(Execution::Unconfirmed));
                state.scope.instance
            });
            let (driver, info) = open(true)?.await?;
            assert!(
                matches!(info.history.as_slice(),[Event::User{..},Event::Tool{additional_paths,..}] if additional_paths==&["Test.java"])
            );
            driver.reader().context("restored")?.with(|state| {
                assert_ne!(state.scope.instance, instance);
                assert!(state.pending.is_empty());
                assert_eq!(state.execution(), Some(Execution::Succeeded));
                assert!(matches!(state.turns.as_slice(),[turn] if turn.origin==Origin::History));
            });
            driver.shutdown().await;
            assert_eq!(std::fs::read_to_string(marker)?, "write\n");
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(8)).await;
            anyhow::bail!("replay timed out")
        },
    ))
}

#[test]
fn experimental_decline_preserves_stable_chat_and_plan_is_one_turn_only() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let (stable, info) = open("stable", false, false).await?;
            assert!(
                !info
                    .capabilities
                    .iter()
                    .any(|c| matches!(&**c, "ide-read" | "plan-mode" | "thread/sample"))
            );
            stable.shutdown().await;
            let (driver, info) = open("plan-mode", false, false).await?;
            let reader = driver.reader().context("plan reader")?;
            let config = Config::new(NativeProvider::Codex, info);
            let (commands, receiver) = async_channel::bounded(8);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            for (submission, text) in [(1, "/plan question"), (2, "question")] {
                let (reply, _receipt) = oneshot::channel();
                let input = Input::from_blocks(&[text.into()], &config)?;
                commands
                    .send(Command::Prompt {
                        submission,
                        input,
                        reply,
                    })
                    .await?;
                loop {
                    if let Update::Settled(_, result) = incoming.recv().await? {
                        assert_eq!(result?, v1::StopReason::EndTurn);
                        break;
                    }
                }
            }
            reader.with(|state|{
            let first=state.turns.first().expect("plan");
            assert_eq!(first.plan.as_ref().and_then(|plan|plan.explanation.as_deref()),Some("scope"));
            assert!(matches!(&first.items.get("body").expect("formal plan").content,
                crate::session::Content::Text{kind:crate::session::MessageKind::Plan,text} if text=="start and finish"));
            assert!(state.turns.last().expect("next").plan.is_none());
        });
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(8)).await;
            anyhow::bail!("plan fixture timed out")
        },
    ))
}

#[test]
fn concurrent_sessions_with_equal_ids_do_not_share_approval_or_revocation() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let mut instances = Vec::new();
            for _ in 0..2 {
                let (driver, info) = open("ide-calls", false, false).await?;
                let config = Config::new(NativeProvider::Codex, info);
                let authority = driver.authority.clone();
                let reader = driver.reader().context("reader")?;
                let (commands, receiver) = async_channel::bounded(8);
                let (updates, incoming) = async_channel::bounded(8);
                let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
                let (reply, _receipt) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        submission: 1,
                        input: prompt(&config)?,
                        reply,
                    })
                    .await?;
                assert!(matches!(incoming.recv().await?, Update::Configuration(_)));
                let Update::Ide(ticket, _, permit) = incoming.recv().await? else {
                    anyhow::bail!("expected IDE approval")
                };
                instances.push((
                    authority, reader, commands, incoming, worker, ticket, permit,
                ));
            }
            let [left, right] = instances.as_slice() else {
                anyhow::bail!("two sessions")
            };
            let left_id = left.1.with(|state| state.scope.instance);
            let right_id = right.1.with(|state| state.scope.instance);
            assert_ne!(left_id, right_id);
            assert!(!left.6.valid(right_id));
            left.0.revoke();
            assert!(!left.6.valid(left_id) && right.6.valid(right_id));
            for (authority, reader, commands, incoming, worker, ticket, _) in instances {
                authority.revoke();
                commands.send(Command::AccessChanged).await?;
                commands
                    .send(Command::Answer {
                        ticket,
                        answer: json!(55),
                    })
                    .await?;
                assert!(matches!(incoming.recv().await?,Update::Withdraw(id) if id==ticket));
                let Update::Settled(_, result) = incoming.recv().await? else {
                    anyhow::bail!("duplicate IDE prompt")
                };
                assert_eq!(result?, v1::StopReason::EndTurn);
                assert!(reader.with(|state| state.pending.is_empty()));
                drop(commands);
                worker.await?;
            }
            Ok(())
        },
        async {
            executor().timer(Duration::from_secs(8)).await;
            anyhow::bail!("isolation timed out")
        },
    ))
}

#[test]
fn fragmented_live_turn_and_repeated_history_snapshots_converge() -> Result<()> {
    use crate::session::{Content, MessageKind, Origin};
    let expected = "订单🦀订单🦀\n```rust\nlet total = 0;\n```";
    let item = json!({"id":"text","type":"agentMessage","phase":"final_answer","text":expected});
    for seed in 1..=24u64 {
        let mut random = seed;
        let mut projection = codex::Projection::default();
        let mut remaining = expected;
        let mut rendered = String::new();
        while !remaining.is_empty() {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let boundary = remaining.ceil_char_boundary((random % 13 + 1) as usize);
            let (delta, rest) = remaining.split_at(boundary);
            if let Some(Event::Text { text, .. }) = projection.notification(
                "item/agentMessage/delta",
                &json!({"itemId":"text","delta":delta}),
            )? {
                rendered.push_str(&text);
            }
            remaining = rest;
        }
        for _ in 0..2 {
            assert!(
                projection
                    .notification("item/completed", &json!({"item":item}))?
                    .is_none()
            );
        }
        assert_eq!(rendered, expected);
        assert!(
            projection
                .notification(
                    "item/agentMessage/delta",
                    &json!({"itemId":"text","delta":"late"})
                )?
                .is_none()
        );
        let mut replay =
            codex::Projection::new(uuid::Uuid::new_v4(), Path::new("demo"), "chat", None);
        let mut history = Vec::new();
        let turn = json!({"id":"test","status":"completed","items":[item]});
        replay.replay(&turn, &mut history)?;
        replay.replay(&turn, &mut history)?;
        assert_eq!(history.len(), 1);
        let content = |projection: &codex::Projection| {
            projection.core.reader().with(|state| {
                state
                    .turns
                    .first()
                    .and_then(|turn| turn.items.get("text"))
                    .map(|item| item.content.clone())
            })
        };
        assert_eq!(content(&projection), content(&replay));
        assert!(
            matches!(content(&replay),Some(Content::Text{kind:MessageKind::Answer, text}) if text==expected)
        );
        assert!(replay.core.reader().with(|state| {
            state
                .turns
                .first()
                .is_some_and(|turn| turn.origin == Origin::History)
        }));
    }
    Ok(())
}

#[test]
fn diagnostic_window_never_contains_reasoning_bodies_or_tool_payloads() {
    let journal = domain::Journal::new(NativeProvider::Codex, "test".into());
    journal.record(
        None,
        &json!({"method":"item/reasoning/textDelta","params":{"delta":"private"}}),
    );
    journal.record(None,&json!({"method":"item/completed","params":{"item":{"type":"reasoning","content":["private"]}}}));
    journal.record(None,&json!({"method":"item/completed","params":{"item":{"type":"commandExecution","command":"private","aggregatedOutput":"private"}}}));
    let recent = journal.snapshot();
    assert_eq!(recent.len(), 2);
    assert!(
        recent
            .iter()
            .all(|event| !event.payload.to_string().contains("private"))
    );
}

#[test]
fn claude_journal_never_retains_tool_payloads_or_prompts() {
    let journal = domain::Journal::new(NativeProvider::Claude, "test".into());
    journal.record(Some("one"), &json!({"method":"event","params":{
        "type":"tool","output":"private marker","raw":{"message":"private marker"},"command":"private marker"
    }}));
    let events = journal.snapshot();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["type"], "tool");
    assert!(!events[0].payload.to_string().contains("private marker"));
}

#[cfg(all(target_os = "macos", feature = "e2e"))]
mod sdk_ide;
