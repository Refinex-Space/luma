use super::*;
use anyhow::{Context as _, ensure};
use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, io::BufReader};
use smol::net::TcpListener;
use std::fs;

const SAMPLE_MARKER: &str = "luma-sample-fixture";

async fn respond(listener: TcpListener, sample: bool, dynamic: bool, editor: bool) -> Result<()> {
    let mut index = 0;
    let contract: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/code-contract.json"))?;
    let mut stale = String::new();
    let expected = if editor {
        5 + contract.len() + crate::resources::tests::STEPS
    } else if sample || dynamic {
        3
    } else {
        2
    };
    let resource_start = 4 + contract.len();
    let mut resource_reference = String::new();
    let mut reference = String::new();
    while index < expected {
        let (stream, _) = listener.accept().await?;
        let mut stream = BufReader::new(stream);
        let mut method = String::new();
        stream.read_line(&mut method).await?;
        let mut size = None;
        loop {
            let mut line = String::new();
            ensure!(stream.read_line(&mut line).await? != 0, "missing headers");
            if line == "\r\n" {
                break;
            }
            let header = line.to_ascii_lowercase();
            ensure!(
                !header.starts_with("authorization:"),
                "unexpected credentials"
            );
            if let Some(bytes) = header.strip_prefix("content-length:") {
                size = Some(bytes.trim().parse::<usize>()?);
            }
        }
        if !method.starts_with("POST /v1/responses ") {
            stream
                .get_mut()
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            continue;
        }
        index += 1;
        let size = size
            .filter(|size| *size < 1024 * 1024)
            .context("invalid body size")?;
        let mut request = vec![0; size];
        stream.read_exact(&mut request).await?;
        if sample {
            let request = std::str::from_utf8(&request)?;
            ensure!(
                request.contains(SAMPLE_MARKER) == (index == 2),
                "sample instruction leaked across turns"
            );
            if index == 2 {
                ensure!(
                    request.contains("first") && request.contains("ready"),
                    "sample omitted source context"
                );
            }
        }
        if dynamic {
            let request = std::str::from_utf8(&request)?;
            ensure!(
                request.contains("luma_project_overview_v1"),
                "dynamic tool missing from actual request"
            );
            if index == 2 {
                ensure!(
                    request.contains("luma-ide-read-denied"),
                    "missing IDE denial in follow-up request"
                );
            }
        }
        let code_arguments = if editor {
            let payload: Value = serde_json::from_slice(&request)?;
            ensure!(
                payload["tools"].as_array().is_some_and(|tools| tools
                    .iter()
                    .any(|tool| tool["name"] == crate::code::NAME)),
                "code discovery"
            );
            let resource_names = ["database.catalog", "ssh.browse", "browser.snapshot"];
            ensure!(
                payload["tools"].as_array().is_some_and(|tools| tools
                    .iter()
                    .any(|tool| tool["name"] == crate::resources::NAME)),
                "resource discovery"
            );
            if index > 1 {
                let result = payload["input"]
                    .as_array()
                    .and_then(|items| {
                        items
                            .iter()
                            .rev()
                            .find(|item| item["type"] == "function_call_output")
                    })
                    .context("missing editor result")?;
                let text = result["output"]
                    .as_str()
                    .or_else(|| result["output"][0]["text"].as_str())
                    .context("invalid editor result")?;
                if index > resource_start && index < expected {
                    let step = index - resource_start - 1;
                    let action = resource_names
                        .get(step / 4)
                        .context("invalid resource step")?;
                    let group = action.split_once('.').context("group")?.0;
                    match step % 4 {
                        0 => {
                            let reply: Value = serde_json::from_str(text)?;
                            resource_reference = reply["data"]["resources"][0]["reference"]
                                .as_str()
                                .context("missing resource")?
                                .to_owned();
                        }
                        1 => {
                            let reply: Value = serde_json::from_str(text)?;
                            ensure!(
                                reply["data"]["marker"] == format!("approved-{group}"),
                                "resource read"
                            );
                        }
                        2 => ensure!(text.contains("denied")),
                        _ => ensure!(text.contains("not_shared")),
                    }
                } else if index == 2 || index == 4 {
                    let body: Value = serde_json::from_str(text)?;
                    ensure!(
                        body["locations"][0]["path"] == "main.rs"
                            && body["locations"][0]["byteColumn"] == 5,
                        "missing location"
                    );
                    if index == 2 {
                        ensure!(
                            body["data"]["text"] == "draft" && body["data"]["unsaved"] == true,
                            "missing unsaved text"
                        );
                    } else {
                        ensure!(
                            body["data"]["applied"] == true && body["data"]["saved"] == false,
                            "missing edit"
                        );
                    }
                    stale = reference.clone();
                    reference = body["reference"]
                        .as_str()
                        .context("missing reference")?
                        .to_owned();
                } else {
                    ensure!(
                        text.contains(if index > 4 && index < expected {
                            "stale"
                        } else {
                            "denied"
                        }),
                        "missing refusal at {index}"
                    );
                }
            }
            match index {
                1 => Some(json!({"action":"selection"})),
                step if (resource_start..expected - 1).contains(&step) => {
                    let index = step - resource_start;
                    let action = resource_names.get(index / 4).context("invalid group")?;
                    let group = action.split_once('.').context("group")?.0;
                    Some(if index.is_multiple_of(4) {
                        json!({"action":format!("{group}.list")})
                    } else {
                        json!({"action":action,"reference":resource_reference})
                    })
                }
                4.. if index < resource_start => {
                    let mut check = contract
                        .get(index - 4)
                        .context("missing contract action")?
                        .clone();
                    check["reference"] = json!(stale);
                    Some(check)
                }
                2.. if index < expected => Some(
                    json!({"action":"replace","reference":reference,"value":if index==3{"fixed"}else{"forbidden"}}),
                ),
                _ => None,
            }
        } else {
            None
        };
        let message = json!({"id":format!("msg_{index}"),"type":"message","role":"assistant","phase":"final_answer","content":[]});
        let mut body = String::new();
        for (kind, mut value) in [
            (
                "response.created",
                json!({"response":{"id":format!("resp_{index}")}}),
            ),
            ("response.output_item.added", json!({"item":message})),
            ("response.output_text.delta", json!({"delta":"ready"})),
            (
                "response.output_item.done",
                json!({"item":{"id":message["id"],"type":"message","role":"assistant","phase":"final_answer","status":"completed","content":[{"type":"output_text","text":"ready"}]}}),
            ),
            (
                "response.completed",
                json!({"response":{"id":format!("resp_{index}"),"usage":{"input_tokens":16,"output_tokens":4,"total_tokens":20}}}),
            ),
        ] {
            if let Some(arguments) = &code_arguments {
                match kind {
                    "response.output_text.delta" => continue,
                    "response.output_item.added" | "response.output_item.done" => {
                        value["item"] = json!({"type":"function_call","id":format!("fc_code{index}"),"name":if (resource_start..expected-1).contains(&index){crate::resources::NAME}else{crate::code::NAME},"call_id":format!("call_code{index}"),"arguments":arguments.to_string()});
                    }
                    _ => {}
                }
            }
            if dynamic && index == 1 {
                match kind {
                    "response.output_text.delta" => continue,
                    "response.output_item.added" | "response.output_item.done" => {
                        value["item"] = json!({"type":"function_call","id":"fc_project","name":"luma_project_overview_v1","call_id":"call_project","arguments":"{}"});
                    }
                    _ => {}
                }
            }
            value["type"] = kind.into();
            body.push_str(&format!("event: {kind}\ndata: {value}\n\n"));
        }
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.get_mut().write_all(headers.as_bytes()).await?;
        stream.get_mut().write_all(body.as_bytes()).await?;
    }
    Ok(())
}

// This exercises the installed App Server, including Tokio's real child reaper.
// The model and hook run inside an isolated temporary project. No personal
// account, user configuration or public endpoint is available to the fixture.
#[test]
fn codex_finishes_two_turns_with_real_stop_hooks() -> Result<()> {
    smol::block_on(smol::future::or(run(false, false), async {
        executor().timer(Duration::from_secs(25)).await;
        anyhow::bail!("Codex hook fixture timed out")
    }))
}

#[test]
fn codex_sampling_keeps_a_real_app_server_thread_unchanged() -> Result<()> {
    smol::block_on(smol::future::or(run(true, false), async {
        executor().timer(Duration::from_secs(30)).await;
        anyhow::bail!("Codex sampling fixture timed out")
    }))
}

#[test]
fn real_app_server_discovers_ide_tool_and_returns_decline_without_execution() -> Result<()> {
    smol::block_on(smol::future::or(run(false, true), async {
        executor().timer(Duration::from_secs(30)).await;
        anyhow::bail!("Codex IDE discovery timed out")
    }))
}

async fn run(sample: bool, dynamic: bool) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let cwd = root.join("workspace");
    let home = root.join("codex");
    fs::create_dir(&cwd)?;
    fs::create_dir(&home)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let model = smol::spawn(respond(listener, sample, dynamic, false));
    let hooks = home.join("hooks.json");
    fs::write(
        &hooks,
        serde_json::to_vec(
            &json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/usr/bin/true","timeout":3}]}]}}),
        )?,
    )?;
    let mut wire = fixture_wire(&root, &home, &cwd, port)?;
    let version = codex::initialize(&mut wire, "test").await?;
    if sample {
        ensure!(
            codex::supports_sample(&version),
            "sampling fixture requires a supported Codex version"
        );
    }
    let account = wire
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    ensure!(account["account"].is_null(), "fixture must be signed out");
    let entries = wire.call("hooks/list", json!({"cwds":[cwd]})).await?;
    let hook = entries["data"][0]["hooks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["sourcePath"] == json!(hooks) && item["command"] == "/usr/bin/true")
        .context("test hook not discovered")?;
    let key = codex::string(hook, "key")?;
    let accept_fixture = json!({
        "keyPath": "hooks.state",
        "value": {(key): {"trusted_hash":hook["currentHash"]}},
        "mergeStrategy": "upsert"
    });
    wire.call("config/value/write", accept_fixture).await?;
    let mut start = json!({
        "cwd":cwd, "modelProvider":"fixture", "sandbox":"read-only",
        "approvalPolicy":"on-request", "approvalsReviewer":"user"
    });
    if dynamic {
        start["dynamicTools"] = json!([ide::definition()]);
        start["historyMode"] = json!("paginated");
    }
    let opened = wire.call("thread/start", start).await?;
    ensure!(opened["modelProvider"] == "fixture", "unexpected model");
    let thread = codex::string(&opened["thread"], "id")?;
    let mut projection = codex::Projection::new(wire.instance_id(), &cwd, &thread, None);
    let mut calls = 0;
    // Only export the isolated first turn. Construct every field from an
    // allowlist; never persist raw frames, home paths, arguments, or IDs.
    let mut visible = Vec::new();
    for question in ["first", "followup"] {
        // The fixture returns only text and runs under an outer OS sandbox. Exercise the
        // granular approval handshake, then explicitly return to read-only on the same wire.
        let mode = if question == "first" && !dynamic {
            "full-access"
        } else {
            "read-only"
        };
        let input = json!({"content":[{"type":"text","text":question}],"model":"gpt-5.4","permissionMode":mode});
        let started = wire
            .call("turn/start", codex::turn_params(&thread, input, None)?)
            .await?;
        let id = codex::string(&started["turn"], "id")?;
        projection.begin(&id, None, crate::session::Origin::Live)?;
        let mut hook_started = false;
        let mut hook_completed = false;
        loop {
            let event = wire.next().await?;
            let params = &event["params"];
            if params["threadId"] != thread {
                continue;
            }
            if params["turnId"] == id && event.get("id").is_none() {
                projection.notification(event["method"].as_str().context("event type")?, params)?;
            }
            if !sample
                && !dynamic
                && question == "first"
                && std::env::var_os("LUMA_TEST_CAPTURE_STOP").is_some()
            {
                let method = event["method"].as_str().context("notification")?;
                let item = &params["item"];
                let payload = match method {
                    "item/agentMessage/delta" if params["turnId"] == id => {
                        let delta = codex::string(params, "delta")?;
                        ensure!("ready".contains(&delta), "unexpected model delta");
                        Some(json!({"itemId":"answer","delta":delta}))
                    }
                    "item/completed"
                        if params["turnId"] == id && item["type"] == "agentMessage" =>
                    {
                        ensure!(item["text"] == "ready");
                        Some(
                            json!({"item":{"id":"answer","type":"agentMessage","text":item["text"],
                            "phase":item["phase"].as_str().filter(|phase| *phase=="final_answer")}}),
                        )
                    }
                    "hook/started" | "hook/completed"
                        if params["turnId"] == id && params["run"]["eventName"] == "stop" =>
                    {
                        let run = &params["run"];
                        ensure!(run["executionMode"] == "sync");
                        Some(
                            json!({"run":{"id":"stop","eventName":"stop","executionMode":"sync",
                            "status":run["status"].as_str().filter(|status|matches!(*status,"running"|"inProgress"|"completed"))}}),
                        )
                    }
                    "turn/completed"
                        if params["turn"]["id"] == id
                            && params["turn"]["status"] == "completed" =>
                    {
                        Some(json!({"turn":{"id":"order","status":"completed"}}))
                    }
                    _ => None,
                };
                if let Some(params) = payload {
                    visible.push(json!({"method":method,"params":params}));
                }
            }
            match event["method"].as_str() {
                Some("item/tool/call") if dynamic => {
                    ensure!(params["turnId"] == id, "unrelated turn");
                    ide::validate(params)?;
                    calls += 1;
                    wire.write(json!({"id":event["id"],"result":ide::response(Err("luma-ide-read-denied"))})).await?;
                }
                Some("error") => {
                    anyhow::bail!("Local fixture error: {}", params["error"]["codexErrorInfo"])
                }
                Some("hook/started")
                    if params["turnId"] == id && params["run"]["eventName"] == "stop" =>
                {
                    hook_started = true;
                }
                Some("hook/completed")
                    if params["turnId"] == id && params["run"]["eventName"] == "stop" =>
                {
                    ensure!(
                        params["run"]["status"] == "completed",
                        "Stop hook did not exit cleanly"
                    );
                    hook_completed = true;
                }
                Some("turn/completed") if params["turn"]["id"] == id => {
                    ensure!(
                        hook_started && hook_completed && params["turn"]["status"] == "completed",
                        "missing successful hook or turn"
                    );
                    ensure!(projection.core.settle(
                        &id,
                        crate::session::Execution::Succeeded,
                        crate::session::Origin::Live
                    ));
                    break;
                }
                _ => {}
            }
        }
        if sample && question == "first" {
            let result = wire
                .call(
                    "thread/sample",
                    json!({
                        "threadId": thread, "expectedTurnId": id,
                        "prompt": format!("Do not call tools or modify files. {SAMPLE_MARKER}"),
                        "turnTrigger":"automation", "effort":"low", "disableMcp":true
                    }),
                )
                .await?;
            ensure!(
                result["sourceTurnId"] == id && result["text"] == "ready",
                "unusable sample"
            );
            ensure!(
                result["inputTokens"] == 16 && result["outputTokens"] == 4,
                "missing sample usage"
            );
            let history = wire
                .call(
                    "thread/read",
                    json!({"threadId":thread,"includeTurns":true}),
                )
                .await?;
            let turns = history["thread"]["turns"]
                .as_array()
                .context("missing turns")?;
            ensure!(
                turns.len() == 1 && turns.first().is_some_and(|turn| turn["id"] == id),
                "sample changed thread history"
            );
            ensure!(
                !history.to_string().contains(SAMPLE_MARKER),
                "sample was persisted"
            );
        }
    }
    ensure!(
        calls == usize::from(dynamic),
        "unexpected number of actual calls"
    );
    projection.core.reader().with(|snapshot|{
        assert_eq!(snapshot.turns.len(),2);
        for turn in &snapshot.turns {
            assert!(turn.state.terminal());
            assert!(turn.items.values().any(|item|matches!(&item.content,crate::session::Content::Text{text,..} if text=="ready")));
        }
    });
    model.await?;
    wire.shutdown().await;
    if !visible.is_empty() {
        println!("LUMA_STOP_TRACE {}", Value::Array(visible));
    }
    Ok(())
}

fn fixture_wire(root: &Path, home: &Path, cwd: &Path, port: u16) -> Result<wire::Wire> {
    let binary = which::which("codex")?.canonicalize()?;
    let sandbox = format!(
        r#"(version 1)
(allow default)
(deny network-outbound)
(deny network-inbound)
(allow network-outbound (remote ip "localhost:{port}"))
(deny file-read* file-write* (subpath "/Users"))
(allow file-read* (literal {}))
(deny file-write*)
(allow file-write* (subpath {}) (literal "/dev/null"))"#,
        json!(binary),
        json!(root)
    );
    fs::write(
        home.join("config.toml"),
        format!(
            r#"model_provider = "fixture"
model = "gpt-5.4"
check_for_update_on_startup = false
cli_auth_credentials_store = "file"
chatgpt_base_url = "http://127.0.0.1:{port}/backend-api"
openai_base_url = "http://127.0.0.1:{port}/v1"
[analytics]
enabled = false
[features]
enable_request_compression = false
[model_providers.fixture]
name = "fixture"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
requires_openai_auth = false
request_max_retries = 0
stream_max_retries = 0
"#
        ),
    )?;
    let mut command = Process::new("/usr/bin/sandbox-exec");
    command
        .env_clear()
        .args(["-p", &sandbox])
        .arg(binary)
        .args(["app-server", "--listen", "stdio://"])
        .env("HOME", root)
        .env("CODEX_HOME", home)
        .env("TMPDIR", root)
        .env("SHELL", "/bin/sh")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .current_dir(cwd);
    mask_child_signal(&mut command);
    wire::Wire::spawn(launch::Launch {
        command,
        cwd: cwd.to_path_buf(),
        executor: executor(),
        module: None,
        executable: None,
    })
}

#[gpui::test]
async fn real_app_server_code_selection_decline_edit_and_revoke(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    smol::future::or(editor_exchange(cx), async {
        executor().timer(Duration::from_secs(45)).await;
        anyhow::bail!("Codex IDE timeout")
    })
    .await
    .expect("installed App Server code exchange");
}

async fn editor_exchange(cx: &mut gpui::TestAppContext) -> Result<()> {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let cwd = root.join("order 示例");
    let home = root.join("codex");
    fs::create_dir(&cwd)?;
    fs::create_dir(&home)?;
    let file = cwd.join("main.rs");
    fs::write(&file, "let disk = 1;")?;
    let files = crate::e2e_tests::init_test(cx).await;
    files
        .insert_tree(&cwd, json!({"main.rs":"let disk = 1;"}))
        .await;
    let project = Project::test(files, [cwd.as_path()], cx).await;
    cx.run_until_parked();
    let path = cx.update(|cx| -> Result<_> {
        let store = project.read(cx).worktree_store();
        let tree = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("worktree")?
            .read(cx)
            .id();
        trusted_worktrees::init(Default::default(), cx);
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx)
            .context("trust")?
            .update(cx, |trusted, cx| {
                trusted.trust(&store, HashSet::from_iter([PathTrust::Worktree(tree)]), cx)
            });
        project
            .read(cx)
            .find_project_path(&file, cx)
            .context("workspace source")
    })?;
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path, cx))
        .await?;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(4..8, "draft")], None, cx);
    });
    let session = cx.update(|cx| crate::code::Session::new(&project, &buffer, 4..9, true, cx))?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let mut wire = fixture_wire(&root, &home, &cwd, port)?;
    let model = smol::spawn(respond(listener, false, false, true));
    let version = codex::initialize(&mut wire, "test").await?;
    let result=wire.call("thread/start",json!({"cwd":cwd,"modelProvider":"fixture","sandbox":"workspace-write","approvalPolicy":"on-request","approvalsReviewer":"user",
        "historyMode":"paginated","dynamicTools":[ide::definition(),crate::code::definition(),crate::resources::definition()]})).await?;
    let id = codex::string(&result["thread"], "id")?;
    let input = json!({"content":[{"type":"text","text":"exercise local editor only"}],"model":"gpt-5.4","permissionMode":"workspace-write"});
    let begin = wire
        .call("turn/start", codex::turn_params(&id, input, None)?)
        .await?;
    let turn = codex::string(&begin["turn"], "id")?;
    let authority = ide::Authority::fixture(wire.instance_id());
    let mut resources = crate::resources::tests::Fixture::for_project(&project, cx)?;
    let mut calls = HashSet::default();
    let contract: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/code-contract.json"))?;
    loop {
        let event = wire.next().await?;
        let params = &event["params"];
        match event["method"].as_str() {
            Some("item/tool/call") => {
                ensure!(
                    params["threadId"] == id
                        && params["turnId"] == turn
                        && (params["tool"] == crate::code::NAME
                            || params["tool"] == crate::resources::NAME)
                        && params["namespace"].is_null(),
                    "wrong scope"
                );
                ensure!(calls.insert(codex::string(params, "callId")?), "duplicate");
                if params["tool"] == crate::resources::NAME {
                    let request = crate::resources::parse(&params["arguments"])?;
                    let permit = authority
                        .issue()
                        .context("missing authority")?
                        .with_code(Some(request));
                    let value = resources.answer(&permit, cx).await?;
                    wire.write(json!({"id":event["id"],"result":permit.code_result(value)}))
                        .await?;
                    continue;
                }
                let request = crate::code::Request::parse(&params["arguments"])?;
                let permit = authority
                    .issue()
                    .context("access unavailable")?
                    .with_code(Some(request.clone()));
                if (4..=3 + contract.len()).contains(&calls.len()) {
                    ensure!(
                        contract
                            .get(calls.len() - 4)
                            .is_some_and(|case| case["action"] == request.action)
                    );
                    let plan = cx.update(|cx| session.prepare(request, cx)).await;
                    ensure!(matches!(plan,Err(error) if error.to_string()=="stale"));
                    wire.write(
                        json!({"id":event["id"],"result":permit.code_result(json!("stale"))}),
                    )
                    .await?;
                    continue;
                }
                let plan = cx.update(|cx| session.prepare(request, cx)).await?;
                let value = match calls.len() {
                    1 => {
                        ensure!(plan.detail.contains("draft"));
                        cx.update(|cx| plan.execute(cx)).await?
                    }
                    2 => {
                        ensure!(plan.detail.contains("- draft\n+ forbidden"));
                        json!(false)
                    }
                    3 => {
                        ensure!(plan.detail.contains("- draft\n+ fixed"));
                        cx.update(|cx| plan.execute(cx)).await?
                    }
                    count if count == 4 + contract.len() + crate::resources::tests::STEPS => {
                        authority.revoke();
                        ensure!(!permit.valid_for_code());
                        json!(false)
                    }
                    _ => anyhow::bail!("extra call"),
                };
                wire.write(json!({"id":event["id"],"result":permit.code_result(value)}))
                    .await?;
            }
            Some("turn/completed") if params["turn"]["id"] == turn => {
                ensure!(params["turn"]["status"] == "completed", "unfinished turn");
                break;
            }
            Some("error") => anyhow::bail!("App Server error"),
            _ => {}
        }
    }
    model.await?;
    ensure!(
        calls.len() == 4 + contract.len() + crate::resources::tests::STEPS
            && authority.issue().is_none()
    );
    resources.verify();
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "let fixed = 1;"
    );
    assert_eq!(fs::read_to_string(file)?, "let disk = 1;");
    eprintln!(
        "Codex {version}: discovered, draft and location delivered, decline, edit, 22 stale actions rejected, revoked response withheld. Disk unchanged."
    );
    wire.shutdown().await;
    Ok(())
}
