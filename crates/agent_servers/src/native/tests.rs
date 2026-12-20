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

async fn open(scenario: &str, resume: bool, fork: bool) -> Result<(runtime::Driver, SessionInfo)> {
    runtime::Driver::open(
        NativeProvider::Codex,
        launch(scenario)?,
        resume.then(|| "thread-1".to_string()),
        fork,
        "1.0".to_string(),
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
        assert_eq!(config.config_options().len(), 2);
        Ok(())
    })
}

fn prompt(config: &Config) -> Result<Input> {
    Input::from_blocks(
        &[acp::ContentBlock::Text(acp::TextContent::new("question"))],
        config,
    )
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
            let (driver, info) =
                runtime::Driver::open(NativeProvider::Claude, server, None, false, "1".into())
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

#[gpui::test]
async fn close_drains_the_owned_host_and_corrections_replace_keyed_text(
    cx: &mut gpui::TestAppContext,
) {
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
    let (driver, info) =
        runtime::Driver::open(NativeProvider::Claude, fixture, None, false, "test".into())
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
