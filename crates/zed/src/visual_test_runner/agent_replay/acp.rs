use super::{
    CHART, COMMAND, DRAFT, FILES, INTRO, PROMPT, RESULT, Recording, acp_v2, edit, gate, output,
    visual_attachment, wait, wait_for_advance,
};
use acp_thread::{AcpThread, AgentThreadEntry, AssistantMessageChunk, ThreadStatus};
use agent_servers::{AcpIdeStatus, AcpIdeTools};
use agent_ui::{Agent, AgentPanel, AgentThreadSource, NewThreadChoice, ToggleNewThreadMenu};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{Entity, Modifiers, VisualTestAppContext, point, px};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};
use util::ResultExt as _;
use workspace::Workspace;

pub(super) const PRIMARY: &str = "Atlas";
const LIMITED: &str = "Codex";
const OVERVIEW: &str = "核对已索引文件数，撤权后再试。";
const TOOL: &str = "luma_project_overview_v1";
const DENIED: &str = "项目访问权限已撤销，第二次请求被拒绝。";
pub(crate) const SERVERS: [&str; 3] = [PRIMARY, LIMITED, agent_servers::CODEX_ID];

fn options(model: &str, ide: bool) -> Value {
    let mut options = vec![
        json!({"id":"model","name":"模型","category":"model","type":"select","currentValue":model,
        "options":[{"value":"base","name":"Atlas Base"},{"value":"pro","name":"Atlas Pro"}]}),
    ];
    if model == "base" {
        options.push(json!({"id":"speed","name":"速度","category":"speed","type":"select","currentValue":"normal",
            "options":[{"value":"normal","name":"标准"},{"value":"fast","name":"快速"}]}));
    }
    if ide {
        options.push(json!({"id":"mode","name":"模式","category":"mode","type":"select",
            "currentValue":"full-access","options":[{"value":"full-access","name":"允许项目任务"}]}));
    }
    Value::Array(options)
}

fn update(session: &str, update: Value) {
    println!(
        "{}",
        json!({"jsonrpc":"2.0","method":"session/update",
        "params":{"sessionId":session,"update":update}})
    );
}

pub(super) fn message(session: &str, text: &str) {
    update(
        session,
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
    );
}

fn content(text: &str) -> Value {
    json!([{"type":"content","content":{"type":"text","text":text}}])
}

pub(super) fn fence(gates: &Path, number: u64) -> Result<()> {
    update(
        PRIMARY,
        json!({"sessionUpdate":"usage_update","used":1000+number,"size":64000}),
    );
    wait_for_advance(gates.join(format!("advance-{number}")), number)
}

fn plan(completed: usize) {
    let entries = [
        "检查订单计算逻辑",
        "补充空订单用例",
        "运行 OrderServiceTest",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, content)| {
        let status = match index.cmp(&completed) {
            std::cmp::Ordering::Less => "completed",
            std::cmp::Ordering::Equal => "in_progress",
            std::cmp::Ordering::Greater => "pending",
        };
        json!({"content":content,"status":status,"priority":"medium"})
    })
    .collect::<Vec<_>>();
    update(PRIMARY, json!({"sessionUpdate":"plan","entries":entries}));
}

fn start_order(gates: &Path, root: &Path) -> Result<()> {
    for (index, text) in INTRO.iter().enumerate() {
        message(PRIMARY, text);
        if index + 1 == INTRO.len() {
            plan(0);
        }
        fence(gates, index as u64 + 1)?;
    }
    for (index, name) in FILES.iter().enumerate() {
        update(
            PRIMARY,
            json!({"sessionUpdate":"tool_call","toolCallId":format!("read-{index}"),
            "title":format!("Read {name}"),"kind":"read","status":"in_progress",
            "locations":[{"path":root.join(name)}]}),
        );
    }
    fence(gates, 4)?;
    for index in (0..FILES.len()).rev() {
        update(
            PRIMARY,
            json!({"sessionUpdate":"tool_call_update","toolCallId":format!("read-{index}"),
            "status":"completed"}),
        );
    }
    plan(1);
    fence(gates, 5)?;
    let patch = edit();
    for (index, change) in patch["changes"]
        .as_array()
        .context("missing changes")?
        .iter()
        .enumerate()
    {
        let name = change["path"].as_str().context("missing file")?;
        let diff = change["diff"].as_str().context("missing diff")?;
        update(
            PRIMARY,
            json!({"sessionUpdate":"tool_call","toolCallId":format!("edit-{index}"),
            "title":name,"kind":"edit","status":"completed",
            "locations":[{"path":root.join(name),"line":if index==0 {12} else {21}}],
            "content":content(&format!("~~~diff\n{diff}\n~~~"))}),
        );
    }
    plan(2);
    fence(gates, 6)?;
    println!(
        "{}",
        json!({"jsonrpc":"2.0","id":"order-check","method":"session/request_permission",
        "params":{"sessionId":PRIMARY,"toolCall":{"toolCallId":"maven","kind":"execute",
            "title":COMMAND,"content":content(&format!("工作目录 · {}",root.display()))},
        "options":[{"optionId":"allow","name":"允许一次","kind":"allow_once"},
            {"optionId":"deny","name":"拒绝","kind":"reject_once"}]}})
    );
    Ok(())
}

fn finish_order(gates: &Path) -> Result<()> {
    // ACP v1 replaces the previous content on every tool_call_update.
    let mut log = String::new();
    for index in 0..4 {
        log.push_str(&output(index));
        update(
            PRIMARY,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"maven","title":COMMAND,
            "kind":"execute","status":if index == 3 {"completed"} else {"in_progress"},"content":content(&log)}),
        );
        fence(gates, 7 + index as u64)?;
    }
    plan(3);
    for (index, text) in CHART.iter().enumerate() {
        message(PRIMARY, text);
        fence(gates, 11 + index as u64)?;
    }
    update(
        PRIMARY,
        json!({"sessionUpdate":"agent_message_chunk","content":
        {"type":"image","mimeType":"image/png","data":visual_attachment()?}}),
    );
    fence(gates, 14)?;
    message(PRIMARY, RESULT);
    Ok(())
}

pub(super) struct Relay {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.child.kill().log_err();
        self.child.wait().log_err();
    }
}

impl Relay {
    fn discover(server: &Value) -> Result<Self> {
        let runner = std::env::current_exe()?;
        // Never run a command or inherit arbitrary environment variables from an
        // ACP message. The only allowed peer is the runner's own stdio adapter.
        ensure!(
            server["command"] == json!(runner) && server["args"] == json!(["--luma-acp-stdio"])
        );
        let pair = server["env"]
            .as_array()
            .and_then(|variables| variables.iter().find(|var| var["name"] == "LUMA_ACP_PAIR"))
            .and_then(|var| var["value"].as_str())
            .context("missing relay pairing")?;
        let mut child = Command::new(runner)
            .arg("--luma-acp-stdio")
            .env_clear()
            .env("LUMA_ACP_PAIR", pair)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().context("missing MCP output")?);
        let mut relay = Self { child, output };
        let initialized = relay.request(1, "initialize", json!({
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":PRIMARY,"version":"1.0.0"}
        }))?;
        ensure!(initialized["capabilities"]["tools"].is_object());
        relay.write(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        let list = relay.request(2, "tools/list", json!({}))?;
        ensure!(
            list["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == TOOL)),
            "MCP discovery failed"
        );
        Ok(relay)
    }

    fn write(&mut self, frame: Value) -> Result<()> {
        let input = self.child.stdin.as_mut().context("missing MCP input")?;
        writeln!(input, "{frame}")?;
        Ok(())
    }

    pub(super) fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let mut line = String::new();
        ensure!(
            self.output.read_line(&mut line)? > 0,
            "MCP closed during {method}"
        );
        let mut response: Value = serde_json::from_str(&line)?;
        ensure!(
            response["id"] == id && response["result"].is_object(),
            "invalid MCP response for {method}"
        );
        Ok(response["result"].take())
    }

    fn overview(&mut self, gates: &Path) -> Result<()> {
        let params =
            json!({"name": TOOL, "arguments": {}, "_meta":{"ai.opencode/sessionID":PRIMARY}});
        let result = self.request(3, "tools/call", params.clone())?;
        let expected = json!({"version":1,"indexedFiles":FILES.len()});
        let text = result["content"][0]["text"]
            .as_str()
            .context("missing overview result")?;
        ensure!(
            result["structuredContent"] == expected
                && serde_json::from_str::<Value>(text)? == expected,
            "wrong index count"
        );
        update(
            PRIMARY,
            json!({"sessionUpdate":"tool_call","toolCallId":"overview-1",
            "title":format!("MCP · {TOOL}"),"kind":"other","status":"completed","content":content(text)}),
        );
        fence(gates, 15)?;
        let denied = self.request(4, "tools/call", params)?;
        ensure!(
            denied["isError"] == true
                && denied.get("structuredContent").is_none()
                && !denied.to_string().contains("indexedFiles"),
            "MCP read survived revocation"
        );
        message(PRIMARY, DENIED);
        Ok(())
    }
}

// The timeline case emits synthetic tool events. The IDE case instead requests
// changes through the host and waits for actual editor and task results.
pub(crate) fn fixture() -> Result<()> {
    let mut args = std::env::args().skip(2);
    let agent = args.next().context("missing agent")?;
    ensure!(matches!(agent.as_str(), PRIMARY | LIMITED));
    let gates = PathBuf::from(args.next().context("missing replay directory")?);
    let ide = args.next().as_deref() == Some("--ide-workbench");
    let mut order = None;
    let mut probed = None;
    let mut model = "base";
    let mut root = None;
    let mut relay = None;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let mut id = request["id"].clone();
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("initialize") => {
                if params["protocolVersion"] == 2 {
                    fs::File::create_new(gates.join(format!("negotiated-{agent}")))?;
                    println!(
                        "{}",
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32022,
                        "message":"Unsupported protocol version","data":{"requested":2,"supported":[1]}}})
                    );
                    return Ok(());
                }
                ensure!(params["protocolVersion"] == 1);
                fs::File::create_new(gates.join(format!("started-{agent}")))?;
                let capabilities = if agent == PRIMARY {
                    json!({"sessionCapabilities":{"options":{}}})
                } else {
                    json!({})
                };
                json!({"protocolVersion":1,"agentCapabilities":capabilities,"authMethods":[],
                    "agentInfo":{"name":agent,"version":"1.0.0"}})
            }
            Some("session/options") => {
                ensure!(agent == PRIMARY && root.is_none() && params.get("mcpServers").is_none());
                probed = Some(params["cwd"].clone());
                json!({"configOptions":options(model, ide)})
            }
            Some("session/new") => {
                ensure!(root.is_none());
                let directory = PathBuf::from(params["cwd"].as_str().context("missing ACP cwd")?);
                ensure!(directory.ends_with("orders"));
                if ide {
                    ensure!(directory.join(super::ide::SERVICE).is_file());
                    ensure!(directory.join(super::ide::CHECKOUT).is_file());
                } else {
                    ensure!(FILES.iter().all(|file| directory.join(file).is_file()));
                }
                root = Some(directory);
                if agent == PRIMARY {
                    ensure!(
                        probed.as_ref() == Some(&params["cwd"]),
                        "missing session options probe"
                    );
                    let server = params["mcpServers"]
                        .as_array()
                        .and_then(|servers| {
                            servers
                                .iter()
                                .find(|server| server["args"] == json!(["--luma-acp-stdio"]))
                        })
                        .context("missing IDE relay in session/new")?;
                    relay = Some(Relay::discover(server)?);
                    json!({"sessionId":agent,"configOptions":options(model, ide)})
                } else {
                    json!({"sessionId":agent})
                }
            }
            Some("session/set_config_option") => {
                if params["configId"] == "speed" {
                    ensure!(params["sessionId"] == PRIMARY && params["value"] == "fast");
                    update(
                        PRIMARY,
                        json!({"sessionUpdate":"usage_update","used":999,"size":64000}),
                    );
                    wait_for_advance(gates.join("advance-0"), 0)?;
                    println!(
                        "{}",
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Speed unavailable"}})
                    );
                    update(
                        PRIMARY,
                        json!({"sessionUpdate":"usage_update","used":1000,"size":64000}),
                    );
                    continue;
                }
                ensure!(
                    params["sessionId"] == PRIMARY
                        && params["configId"] == "model"
                        && params["value"] == "pro"
                );
                model = "pro";
                json!({"configOptions":options(model, ide)})
            }
            Some("session/prompt") => {
                ensure!(params["sessionId"] == agent);
                let prompt = &params["prompt"][0]["text"];
                if agent == LIMITED {
                    ensure!(
                        prompt == DRAFT && !gates.join("await-edit").try_exists()?,
                        "handoff sent without confirmation"
                    );
                    message(LIMITED, "请先预览并附上要检查的代码。");
                } else if ide && prompt == super::ide::RESOURCES {
                    super::ide::resource_requests(
                        relay.as_mut().context("missing resource bridge")?,
                        &gates,
                    )?;
                } else if ide && (prompt == super::ide::PROMPT || prompt == super::ide::FRONTEND) {
                    super::ide::exercise(
                        relay.as_mut().context("missing IDE relay")?,
                        &gates,
                        prompt == super::ide::FRONTEND,
                    )?;
                } else if prompt == OVERVIEW {
                    relay
                        .as_mut()
                        .context("no IDE relay was supplied")?
                        .overview(&gates)?;
                } else {
                    ensure!(prompt == PROMPT && model == "pro" && order.is_none());
                    order = Some(id);
                    start_order(
                        &gates,
                        root.as_deref().context("prompt before session/new")?,
                    )?;
                    continue;
                }
                json!({"stopReason":"end_turn"})
            }
            None if id == "order-check" => {
                ensure!(
                    request["result"]["outcome"]["optionId"] == "allow",
                    "missing command approval"
                );
                id = order.take().context("missing pending prompt")?;
                finish_order(&gates)?;
                json!({"stopReason":"end_turn"})
            }
            Some("session/close") => json!({}),
            _ => bail!("unexpected ACP fixture request"),
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
    }
    Ok(())
}

fn wait_for_agent(
    panel: &Entity<AgentPanel>,
    agent: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    // ACP startup allows time to drain a peer's final error before retrying
    // v1. Pump the GPUI clock at wall speed while the real subprocess runs.
    let start = Instant::now();
    let mut elapsed = Duration::ZERO;
    loop {
        let delta = start.elapsed().saturating_sub(elapsed);
        if delta >= Duration::from_millis(16) {
            cx.advance_clock(delta);
            elapsed += delta;
        }
        cx.run_until_parked();
        if cx.read(|cx| {
            panel
                .read(cx)
                .active_agent_thread(cx)
                .is_some_and(|thread| thread.read(cx).connection().agent_id().as_ref() == agent)
        }) {
            return Ok(());
        }
        ensure!(
            elapsed < Duration::from_secs(20),
            "ACP session did not open for {agent}"
        );
        std::thread::yield_now();
    }
}

pub(super) fn choose(recording: &mut Recording<'_>, cx: &mut VisualTestAppContext) -> Result<()> {
    let handle = recording.handle;
    let panel = recording.panel.clone();
    let paint = |cx: &mut VisualTestAppContext| -> Result<()> {
        for _ in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
        }
        Ok(())
    };
    paint(cx)?;
    cx.update_window(handle.into(), |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
        })
    })?;
    paint(cx)?;
    recording.frame("menu", 300, cx)?;
    cx.dispatch_action(handle.into(), menu::SelectFirst);
    cx.dispatch_action(handle.into(), menu::SelectChild);
    paint(cx)?;
    recording.frame("select-interface", 200, cx)?;
    cx.dispatch_action(handle.into(), menu::SelectParent);
    cx.dispatch_action(handle.into(), menu::SelectFirst);
    for _ in 0..4 {
        cx.dispatch_action(handle.into(), menu::SelectNext);
    }
    cx.dispatch_action(handle.into(), menu::SelectChild);
    paint(cx)?;
    recording.frame("custom", 200, cx)?;
    ensure!(
        cx.read(|cx| {
            let panel = panel.read(cx);
            let connections = panel.connection_store().read(cx);
            panel.terminals(cx).is_empty()
                && agent_servers::NativeProvider::ALL
                    .into_iter()
                    .all(|provider| connections.entry(&Agent::NativeRuntime(provider)).is_none())
                && SERVERS.iter().all(|id| {
                    connections
                        .entry(&Agent::Custom { id: (*id).into() })
                        .is_none()
                })
        }),
        "opening the menu started a runtime"
    );
    let home = PathBuf::from(std::env::var("HOME")?);
    for id in SERVERS {
        ensure!(
            !home.join(format!("started-{id}")).try_exists()?
                && !home.join(format!("negotiated-{id}")).try_exists()?,
            "menu started {id}"
        );
    }
    cx.dispatch_action(handle.into(), menu::SelectParent);
    cx.dispatch_action(handle.into(), menu::SelectPrevious);
    cx.dispatch_action(handle.into(), menu::Confirm);
    wait_for_agent(&panel, PRIMARY, cx)?;
    recording.frame("connected", 200, cx)
}

pub(super) fn select_settings(
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let handle = recording.handle;
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing ACP view")?;
    let config = cx
        .read(|cx| view.read(cx).config_options_view.clone())
        .context("missing ACP options")?;
    use acp_v2::SessionConfigOptionCategory::{Model, Speed};
    for (category, label) in [(Speed, "speeds"), (Model, "models")] {
        ensure!(
            cx.update_window(handle.into(), |_, window, cx| {
                config.update(cx, |config, cx| {
                    config.toggle_category_picker(category.clone(), window, cx)
                })
            })?,
            "unavailable picker {label}"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        recording.frame(label, 200, cx)?;
        cx.dispatch_action(handle.into(), menu::SelectLast);
        cx.dispatch_action(handle.into(), menu::Confirm);
        if category == Speed {
            for (usage, label) in [(999, "speed-requested"), (1000, "speed-rejected")] {
                wait(cx, |cx| {
                    view.read(cx)
                        .thread
                        .read(cx)
                        .token_usage()
                        .and_then(|usage| usage.used_tokens)
                        == Some(usage)
                })
                .with_context(|| format!("missing {label}"))?;
                recording.frame(label, 250, cx)?;
                ensure!(cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == PROMPT);
                if usage == 999 {
                    fs::write(gate(0)?, [])?;
                }
            }
            ensure!(cx.read(|cx| config.read(cx).selected_id(Speed)).as_deref() == Some("normal"));
        }
    }
    wait(cx, |cx| {
        config.read(cx).selected_id(Model).as_deref() == Some("pro")
    })
    .context("ACP model was not selected")?;
    recording.frame("selected", 250, cx)?;
    ensure!(
        cx.read(|cx| config.read(cx).selected_id(Speed)).is_none(),
        "stale speed after replacing options"
    );
    ensure!(
        cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == PROMPT,
        "model change edited the draft"
    );
    Ok(())
}

pub(super) fn verify(
    thread: &Entity<AcpThread>,
    workspace: &Entity<Workspace>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let settings: Value = serde_json::from_slice(&fs::read(paths::settings_file())?)?;
    let defaults = &settings["agent_servers"][PRIMARY]["default_config_options"];
    ensure!(
        defaults == &json!({"model":"pro"}),
        "only the confirmed model should persist"
    );
    cx.read(|cx| -> Result<()> {
        let thread = thread.read(cx);
        let plan = thread.plan().context("missing ACP plan")?;
        ensure!(plan.stats().completed == 3, "incomplete ACP plan");
        let has_image = thread.entries().iter().any(|entry| {
            let AgentThreadEntry::AssistantMessage(message) = entry else {
                return false;
            };
            message.chunks.iter().any(|chunk| {
                let AssistantMessageChunk::Message { block, .. } = chunk else {
                    return false;
                };
                block
                    .source_blocks()
                    .iter()
                    .any(|block| matches!(block, acp_v2::ContentBlock::Image(_)))
            })
        });
        ensure!(has_image, "missing ACP image");
        let (_, call) = thread
            .tool_call(&acp_v2::ToolCallId::new("maven"))
            .context("missing Maven tool")?;
        ensure!(
            call.content()
                .first()
                .and_then(|content| content.text_content(cx))
                == Some((0..4).map(output).collect::<String>().as_str())
        );
        let body = thread
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                AgentThreadEntry::AssistantMessage(message) => Some(message.to_markdown(cx)),
                _ => None,
            })
            .collect::<String>();
        ensure!(
            body.contains(RESULT) && body.contains(&INTRO.concat()),
            "missing ACP response"
        );
        Ok(())
    })?;
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing ACP view")?;
    cx.simulate_click(
        recording.handle.into(),
        point(px(866.), px(617.)),
        Modifiers::none(),
    );
    recording.frame("review", 200, cx)?;
    ensure!(
        cx.read(|cx| {
            let list = &view.read(cx).list_state;
            ["edit-0", "edit-1"].iter().all(|id| {
                thread
                    .read(cx)
                    .tool_call(&acp_v2::ToolCallId::new(*id))
                    .and_then(|(index, _)| list.bounds_for_item(index))
                    .is_some_and(|bounds| {
                        bounds.size.height > px(60.)
                            && bounds.top() < list.viewport_bounds().bottom()
                    })
            })
        }),
        "review action did not reveal both edits"
    );
    view.update(cx, |view, cx| view.scroll_to_end(cx));
    handoff(thread, workspace, recording, cx)?;
    verify_ide(thread, recording, cx)
}

fn handoff(
    thread: &Entity<AcpThread>,
    workspace: &Entity<Workspace>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let handle = recording.handle;
    let panel = recording.panel.clone();
    let source = cx
        .read(|cx| panel.read(cx).active_conversation_view().cloned())
        .context("missing ACP source")?;
    let home = PathBuf::from(std::env::var("HOME")?);
    let guard = home.join("await-edit");
    fs::File::create_new(&guard)?;
    cx.update_window(handle.into(), |_, window, cx| {
        AgentPanel::test_handoff(
            &source,
            workspace,
            NewThreadChoice::External(LIMITED.into()),
            window,
            cx,
        )
    })??;
    let draft = |cx: &gpui::App| {
        let panel = panel.read(cx);
        let agent = panel.active_conversation_view()?.read(cx).agent_key();
        if agent.id().as_ref() != LIMITED
            || panel.active_thread_view(cx).is_some()
            || panel.connection_store().read(cx).entry(agent).is_some()
        {
            return None;
        }
        panel.editor_text(panel.active_thread_id(cx)?, cx)
    };
    wait(cx, |cx| draft(cx).is_some_and(|text| text.contains(RESULT)))
        .context("missing offline handoff to same-name custom ACP agent")?;
    recording.frame("handoff", 300, cx)?;
    let text = cx.read(draft).context("missing handoff text")?;
    ensure!(text.contains(PROMPT) && !text.contains(COMMAND) && !text.contains("BUILD SUCCESS"));
    cx.dispatch_action(handle.into(), editor::actions::SelectAll);
    cx.simulate_input(handle.into(), DRAFT);
    recording.frame("edited", 250, cx)?;
    ensure!(
        cx.read(draft).as_deref() == Some(DRAFT),
        "could not edit the offline handoff"
    );
    ensure!(
        !home.join(format!("started-{LIMITED}")).try_exists()?
            && !home.join(format!("negotiated-{LIMITED}")).try_exists()?
    );
    cx.simulate_click(handle.into(), point(px(985.), px(499.)), Modifiers::none());
    wait_for_agent(&panel, LIMITED, cx).context("missing ACP target after clicking Connect")?;
    recording.frame("recipient-connected", 300, cx)?;
    let target = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("missing ACP target")?;
    ensure!(cx.read(|cx| {
        let target = target.read(cx);
        target.message_editor.read(cx).text(cx) == DRAFT
            && target.thread.read(cx).entries().is_empty()
            && panel.read(cx).terminals(cx).is_empty()
    }));
    fs::remove_file(guard)?;
    cx.update_window(handle.into(), |_, window, cx| {
        target.update(cx, |view, cx| view.send(window, cx))
    })?;
    wait(cx, |cx| {
        let thread = target.read(cx).thread.read(cx);
        thread.entries().len() == 2 && thread.status() == ThreadStatus::Idle
    })
    .context("limited agent did not answer")?;
    recording.frame("limited", 250, cx)?;
    cx.simulate_click(handle.into(), point(px(988.), px(56.)), Modifiers::none());
    recording.frame("limited-details", 200, cx)?;
    ensure!(cx.read(|cx| target.read(cx).details_visible()));
    cx.simulate_click(handle.into(), point(px(866.), px(97.)), Modifiers::none());
    recording.frame("unsupported", 200, cx)?;
    let id = cx.read(|cx| source.read(cx).parent_id());
    cx.update_window(handle.into(), |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.load_agent_thread(
                Agent::Custom { id: PRIMARY.into() },
                id,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });
    })?;
    wait(cx, |cx| {
        panel.read(cx).active_agent_thread(cx).as_ref() == Some(thread)
    })?;
    recording.frame("restored", 250, cx)
}

fn verify_ide(
    thread: &Entity<AcpThread>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let handle = recording.handle;
    let panel = recording.panel.clone();
    let tools = cx
        .read(|cx| AcpIdeTools::for_thread(thread, cx))
        .context("missing MCP bridge")?;
    ensure!(tools.status() == AcpIdeStatus::Discovered && tools.last_read().is_none());
    let view = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("missing restored view")?;
    let right = cx.read(|cx| view.read(cx).list_state.viewport_bounds().right());
    let click = |offset, y, cx: &mut VisualTestAppContext| {
        cx.simulate_click(
            handle.into(),
            point(right - px(offset), px(y)),
            Modifiers::none(),
        )
    };
    click(76., 56., cx);
    recording.frame("session-details", 150, cx)?;
    click(198., 97., cx);
    recording.frame("ide-discovered", 150, cx)?;
    ensure!(cx.read(|cx| view.read(cx).details_visible()));
    cx.update(|cx| tools.verify(cx))?;
    ensure!(tools.last_read().is_none(), "discovery read the project");
    click(76., 56., cx);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text(OVERVIEW, window, cx));
            view.send(window, cx);
        })
    })?;
    wait(cx, |cx| {
        thread.read(cx).pending_permission_requests().count() == 1
    })
    .context("IDE approval was not requested")?;
    recording.frame("ide-approval", 200, cx)?;
    ensure!(tools.status() == AcpIdeStatus::AwaitingApproval && tools.last_read().is_none());
    click(174., 675., cx);
    wait(cx, |cx| {
        thread
            .read(cx)
            .token_usage()
            .and_then(|usage| usage.used_tokens)
            == Some(1015)
    })
    .context("IDE click did not return the expected project overview")?;
    recording.frame("ide-read", 150, cx)?;
    let read_time = tools.last_read().context("missing IDE access audit")?;
    recording.click_row("overview-1", 14., cx)?;
    view.update(cx, |view, cx| view.scroll_to_end(cx));
    recording.frame("ide-result", 200, cx)?;
    click(76., 56., cx);
    recording.frame("ide-overview", 150, cx)?;
    ensure!(cx.read(|cx| view.read(cx).details_visible()));
    click(198., 97., cx);
    recording.frame("ide-tools", 150, cx)?;
    click(46., 407., cx);
    recording.frame("ide-revoke", 150, cx)?;
    ensure!(
        tools.status() == AcpIdeStatus::Revoked,
        "revoke click missed"
    );
    click(76., 56., cx);
    fs::write(gate(15)?, [])?;
    wait(cx, |cx| {
        let thread = thread.read(cx);
        thread.status() == ThreadStatus::Idle && thread.entries().iter().any(|entry|
            matches!(entry,AgentThreadEntry::AssistantMessage(message) if message.to_markdown(cx).contains(DENIED)))
    }).context("revoked access was not denied")?;
    ensure!(tools.last_read() == Some(read_time) && tools.status() == AcpIdeStatus::Revoked);
    recording.frame("ide-denied", 300, cx)
}
