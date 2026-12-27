use super::{
    CHART, COMMAND, FILES, INTRO, PROMPT, RESULT, Recording, acp_v2, edit, gate, opencode, output,
    visual_attachment, wait, wait_for_advance,
};
use acp_thread::{AcpThread, AgentThreadEntry, ThreadStatus};
use agent_servers::{
    NativeCatalog, NativeProvider, SessionTools,
    session::{Content, Execution},
};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{
    Entity, Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, VisualTestAppContext,
    point, px,
};
use serde_json::{Value, json};
use std::{fs, io::BufRead as _, path::PathBuf};

const OVERVIEW: &str = "读取 IDE 项目概览，然后在撤销授权后再次请求。";
const TOOL: &str = "luma_project_overview_v1";
const CLAUDE_MCP_TITLE: &str = "mcp__luma__luma_project_overview_v1";
const PROJECT: &str = "/fixture/orders";

fn event(turn: &str, mut params: Value) {
    params["turnId"] = json!(turn);
    params["sessionId"] = json!("sample");
    println!("{}", json!({"method":"event","params":params}));
}

fn completed(turn: &str) {
    println!(
        "{}",
        json!({"method":"turn/completed","params":{"turn":{"id":turn,"status":"completed"}}})
    );
}

fn request_overview(call: &str, title: &str) {
    event(
        "overview",
        json!({"type":"tool","id":call,"kind":"other","title":title,"status":"running"}),
    );
    println!(
        "{}",
        json!({"id":call,"method":"ide/read","params":{"turnId":"overview","sessionId":"sample",
            "tool":TOOL,"arguments":{},"callId":call}})
    );
}

// Use the same visible work and frame boundaries as Codex. This subprocess only
// speaks the SDK host protocol. It never runs the displayed shell command.
pub(crate) fn fixture(provider: NativeProvider) -> Result<()> {
    let gates = PathBuf::from(
        std::env::args_os()
            .nth(2)
            .context("missing replay directory")?,
    );
    let open_code = provider == NativeProvider::OpenCode;
    let display = std::env::args().nth(3).unwrap_or_default();
    let title = if open_code {
        opencode::MCP_TITLE
    } else {
        CLAUDE_MCP_TITLE
    };
    let advance = |number: u64| wait_for_advance(gates.join(format!("advance-{number}")), number);
    let fence = |turn: &str, number: u64| {
        event(
            turn,
            json!({"type":"usage","used":1000+number,"total":200000,"input":1000,"output":number}),
        );
        advance(number)
    };
    let order = |params| event("order", params);
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let id = &request["id"];
        let params = &request["params"];
        let result = &request["result"];
        if request["method"] == "open" {
            ensure!(
                params["cwd"] == json!(std::env::current_dir()?)
                    && params["ideTool"]["name"] == TOOL
                    && (open_code || params["trustedConfig"] == "isolated")
            );
            let info = if open_code {
                opencode::session_info(&display)
            } else {
                json!({
                    "sessionId":"sample","version":"2.1.358",
                    "capabilities":["model","reasoning","fast","approval","interrupt","files","terminal","usage","ide-read","mcp","skills","subagents"],
                    "model":"sonnet","effort":"medium",
                    "models":[
                        {"id":"sonnet","name":"Claude Sonnet","efforts":["low","medium","high"]},
                        {"id":"opus","name":"Claude Opus","efforts":["low","medium","high","max"],"fast":true}
                    ],
                    "commands":[{"name":"review","description":"Review order changes"}],
                    "claude":{"modes":["default","plan","acceptEdits"],"mode":"default","fast":false,
                        "mcp":[{"name":"luma","status":"connected"}],"agents":["reviewer"],"skills":["verify"],"plugins":[]}
                })
            };
            println!("{}", json!({"id":id,"result":info}));
        } else if request["method"] == "turn/start" {
            let configuration = if open_code {
                opencode::configuration(&display, params)?
            } else {
                ensure!(
                    params["model"] == "opus"
                        && params["claudeMode"] == "acceptEdits"
                        && params["effort"] == "max"
                        && params["fast"] == true,
                    "selected model, effort, Fast and mode did not reach Claude"
                );
                json!({"type":"configuration","state":"confirmed","model":params["model"],
                    "mode":params["claudeMode"],"fast":params["fast"],"effort":params["effort"]})
            };
            let input = &params["content"][0]["text"];
            let turn = if input == OVERVIEW {
                "overview"
            } else {
                "order"
            };
            println!("{}", json!({"id":id,"result":{"turn":{"id":turn}}}));
            event(turn, configuration);
            if open_code {
                event(turn, json!({"type":"delivery","state":"submitted"}));
                event(turn, json!({"type":"delivery","state":"queued"}));
                if turn == "order" {
                    fence(turn, 0)?;
                }
                event(turn, json!({"type":"delivery","state":"delivered"}));
            }
            if turn == "overview" {
                if open_code {
                    opencode::form("form-1");
                } else {
                    request_overview("overview-1", title);
                }
                continue;
            }
            ensure!(input == PROMPT, "SDK draft changed");
            for (index, text) in INTRO.iter().enumerate() {
                order(json!({"type":"text","id":"intro","text":text}));
                fence(turn, index as u64 + 1)?;
            }
            order(json!({"type":"snapshot","id":"intro","text":INTRO.concat(),"thought":false}));
            for (index, path) in FILES.iter().enumerate() {
                order(
                    json!({"type":"tool","id":format!("read-{index}"),"title":"Read","kind":"read","path":path,"status":"running"}),
                );
            }
            fence(turn, 4)?;
            if open_code {
                order(json!({"type":"delivery","state":"reconciling"}));
                advance(opencode::RECONCILE)?;
                order(
                    json!({"type":"snapshot","id":"intro","text":INTRO.concat(),"thought":false}),
                );
            }
            for (index, path) in FILES.iter().enumerate().rev() {
                let read = json!({"type":"tool","id":format!("read-{index}"),"title":"Read","kind":"read","path":path,"status":"completed"});
                if open_code {
                    // The first live notification after recovery can repeat a backfilled snapshot.
                    order(read.clone());
                }
                order(read);
            }
            if open_code {
                order(json!({"type":"delivery","state":"delivered"}));
            }
            fence(turn, 5)?;
            let patch = edit();
            for (index, change) in patch["changes"]
                .as_array()
                .context("missing changes")?
                .iter()
                .enumerate()
            {
                order(
                    json!({"type":"tool","id":format!("edit-{index}"),"title":"Edit","kind":"edit",
                    "path":change["path"],"patch":change["diff"],"status":"completed"}),
                );
            }
            fence(turn, 6)?;
            println!(
                "{}",
                json!({"id":"order-check","method":"approve","params":{
                "turnId":turn,"sessionId":"sample","id":"maven","title":"Bash","detail":format!("{PROJECT}\n{COMMAND}")}})
            );
        } else if id == "order-check" {
            ensure!(result["allow"] == true, "command not approved");
            let mut command = json!({"type":"tool","id":"maven","title":"Bash","kind":"execute",
                "command":COMMAND,"cwd":PROJECT,"status":"running"});
            order(command.clone());
            let mut log = String::new();
            for index in 0..4 {
                let text = output(index);
                log.push_str(&text);
                order(json!({"type":"toolDelta","id":"maven","text":text}));
                fence("order", 7 + index as u64)?;
            }
            command["output"] = json!(log);
            command["status"] = json!("completed");
            command["exitCode"] = json!(0);
            order(command);
            for (index, text) in CHART.iter().enumerate() {
                order(json!({"type":"text","id":"chart","text":text}));
                fence("order", 11 + index as u64)?;
            }
            order(
                json!({"type":"message","id":"preview","role":"assistant","content":[
                {"type":"image","mimeType":"image/png","data":visual_attachment()?}]}),
            );
            fence("order", 14)?;
            order(json!({"type":"text","id":"result","text":RESULT}));
            if open_code {
                order(opencode::accounting(&display)?);
            } else {
                let usage = json!({"input":700,"output":220,"cacheRead":260,"cacheWrite":40,"costUsd":0.0123});
                order(
                    json!({"type":"accounting","turn":usage,"cumulative":usage,"models":{"opus":usage},
                    "limit":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.83}}),
                );
            }
            completed("order");
        } else if open_code && id == "form-1" {
            ensure!(result["action"] == "accept" && result["content"]["scope"] == "project");
            opencode::form("form-2");
        } else if open_code && id == "form-2" {
            ensure!(result["action"] == "accept" && result["content"]["detail"] == "count");
            request_overview("overview-1", title);
        } else if id == "overview-1" {
            let expected = json!({"version":1,"indexedFiles":FILES.len()});
            ensure!(
                result["success"] == true && result["structuredContent"] == expected,
                "incorrect overview"
            );
            event(
                "overview",
                json!({"type":"tool","id":id,"kind":"other","title":title,
                "status":"completed","output":expected.to_string()}),
            );
            fence("overview", 15)?;
            request_overview("overview-2", title);
        } else if id == "overview-2" {
            ensure!(
                result["success"] == false && result.get("structuredContent").is_none(),
                "revoked IDE request leaked data"
            );
            event(
                "overview",
                json!({"type":"tool","id":id,"kind":"other","title":title,"status":"failed"}),
            );
            event(
                "overview",
                json!({"type":"text","id":"denied","text":"已撤销 IDE 访问，后续请求被拒绝。"}),
            );
            completed("overview");
        } else {
            bail!("unexpected {provider:?} fixture call");
        }
    }
    Ok(())
}

pub(super) fn select_settings(
    case: &str,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let handle = recording.handle;
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing SDK view")?;
    let config = cx
        .read(|cx| view.read(cx).config_options_view.clone())
        .context("missing SDK model picker")?;
    use acp_v2::SessionConfigOptionCategory::{Mode, Model, ModelConfig, Speed, ThoughtLevel};
    let open_code = case.starts_with("opencode-");
    let choices = if open_code {
        let provider = opencode::provider(case);
        ensure!(
            cx.read(|cx| config.read(cx).selected_id(ThoughtLevel))
                .is_none()
        );
        vec![
            (Model, "models", "selected", format!("{provider}/base")),
            (Mode, "agents", "agent-selected", "build".to_owned()),
            (
                ModelConfig,
                "variants",
                "variant-selected",
                "variant:opaque-7".to_owned(),
            ),
            (
                Speed,
                "speeds",
                "speed-selected",
                format!("{provider}/quick"),
            ),
        ]
    } else {
        vec![
            (Model, "models", "selected", "opus".to_owned()),
            (ThoughtLevel, "efforts", "effort-selected", "max".to_owned()),
        ]
    };
    for (category, label, selected_label, expected) in choices {
        let opened = cx.update_window(handle.into(), |_, window, cx| {
            config.update(cx, |config, cx| {
                config.toggle_category_picker(category.clone(), window, cx)
            })
        })?;
        ensure!(opened, "SDK picker unavailable: {label}");
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        recording.frame(label, 200, cx)?;
        cx.dispatch_action(handle.into(), menu::SelectLast);
        cx.dispatch_action(handle.into(), menu::Confirm);
        recording.frame(selected_label, 250, cx)?;
        let selected = cx.read(|cx| config.read(cx).selected_id(category));
        ensure!(
            selected.as_ref() == Some(&expected),
            "unexpected selection {selected:?} for {label}, expected {expected}"
        );
        ensure!(
            cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == PROMPT,
            "changing {label} modified the draft"
        );
    }
    if open_code {
        let catalog = cx
            .read(|cx| NativeCatalog::for_thread(&view.read(cx).thread, cx))
            .context("missing OpenCode configuration")?;
        ensure!(catalog.configuration.lines().next() == Some(ui::t("Applies next turn")));
        return Ok(());
    }
    cx.update_window(handle.into(), |_, window, cx| {
        config.update(cx, |config, cx| config.toggle_fast_mode(window, cx));
    })?;
    recording.frame("fast", 150, cx)?;
    let permission = cx.read(|cx| view.read(cx).permission_dropdown_handle.clone());
    cx.update_window(handle.into(), |_, window, cx| permission.show(window, cx))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.simulate_next_frame(cx)
    })?;
    cx.run_until_parked();
    recording.frame("permissions", 200, cx)?;
    ensure!(permission.is_deployed(), "permission picker did not open");
    cx.dispatch_action(handle.into(), menu::SelectLast);
    cx.dispatch_action(handle.into(), menu::Confirm);
    recording.frame("mode-selected", 200, cx)?;
    ensure!(!permission.is_deployed(), "permission picker did not close");
    let mode = cx.read(|cx| {
        NativeCatalog::for_thread(&view.read(cx).thread, cx).and_then(|catalog| catalog.claude_mode)
    });
    ensure!(
        mode.as_deref() == Some("acceptEdits"),
        "unexpected Claude mode {mode:?}"
    );
    ensure!(
        cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == PROMPT,
        "changing settings modified draft"
    );
    Ok(())
}

pub(super) fn allow_once(
    recording: &Recording<'_>,
    tool_id: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let (viewport, row) = cx
        .read(|cx| {
            let view = recording.panel.read(cx).active_thread_view(cx)?;
            let view = view.read(cx);
            let thread = view.thread.read(cx);
            let mut pending = thread.pending_permission_requests();
            let request = pending.next()?.generic_request()?;
            if pending.next().is_some() || &request.session_id != thread.session_id() {
                return None;
            }
            let meta = request.meta.as_ref()?;
            // A shell approval can precede the tool snapshot. Its card is
            // attached to the preceding entry until the command starts.
            let index = if let Some(tool) = meta.get("luma.toolCallId") {
                let id = tool.as_str()?;
                if id != tool_id {
                    return None;
                }
                thread.tool_call(&acp_v2::ToolCallId::new(id))?.0
            } else {
                usize::try_from(meta.get("luma.afterEntry")?.as_u64()?).ok()?
            };
            Some((
                view.list_state.viewport_bounds(),
                view.list_state.bounds_for_item(index)?,
            ))
        })
        .with_context(|| format!("missing approval row for {tool_id}"))?;
    // A short turn ends above the composer. Locate its decision in the measured
    // row instead of assuming a second status line below every approval.
    let position = point(row.right() - px(182.), row.bottom() - px(24.));
    ensure!(
        viewport.contains(&position) && row.contains(&position),
        "approval outside viewport for {tool_id}: {row:?} in {viewport:?}"
    );
    cx.simulate_click(recording.handle.into(), position, Modifiers::none());
    Ok(())
}

pub(super) fn verify(
    case: &str,
    provider: NativeProvider,
    thread: &Entity<AcpThread>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let handle = recording.handle;
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing completed view")?;
    let tools = cx
        .read(|cx| SessionTools::for_thread(thread, cx))
        .context("missing SDK session facts")?;
    let open_code = provider == NativeProvider::OpenCode;
    let version = if open_code { "2.6.7" } else { "2.1.358" };
    tools.facts.with(|facts| -> Result<()> {
        ensure!(facts.scope.agent == provider.id().as_ref() && facts.runtime_version == version);
        ensure!(
            facts.pending.is_empty()
                && facts.execution() == Some(Execution::Succeeded)
                && facts.is_final_answer("result")
        );
        ensure!(
            facts
                .turns
                .last()
                .and_then(|turn| turn.items.get("preview"))
                .is_some_and(|item| matches!(
                    item.content,
                    Content::Attachment {
                        user: false,
                        count: 1
                    }
                )),
            "late image did not reach the transcript"
        );
        for (index, path) in FILES.iter().take(2).enumerate() {
            let tool = facts
                .tool(&format!("edit-{index}"))
                .context("missing SDK edit")?;
            ensure!(
                tool.changes.len() == 1
                    && tool
                        .changes
                        .first()
                        .is_some_and(|change| change.path == *path)
            );
        }
        let command = facts.tool("maven").context("missing SDK shell call")?;
        ensure!(
            command.exit_code == Some(0)
                && command.title == COMMAND
                && command.working_directory.as_deref() == Some(PROJECT)
        );
        let expected = (0..4).map(output).collect::<String>();
        ensure!(
            command.output.as_ref() == Some(&expected),
            "mismatched command output"
        );
        Ok(())
    })?;
    let body = cx.read(|cx| {
        thread
            .read(cx)
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                AgentThreadEntry::AssistantMessage(message) => Some(message.to_markdown(cx)),
                _ => None,
            })
            .collect::<String>()
    });
    for text in [INTRO.concat().as_str(), RESULT] {
        ensure!(
            body.matches(text).count() == 1,
            "missing or duplicated SDK text"
        );
    }
    let catalog = cx
        .read(|cx| NativeCatalog::for_thread(thread, cx))
        .context("missing SDK catalog")?;
    if open_code {
        opencode::verify_catalog(case, &catalog)?;
    } else {
        ensure!(catalog.claude_mode.as_deref() == Some("acceptEdits"));
        let accounting = catalog.accounting.context("missing Claude accounting")?;
        ensure!(accounting.turn.as_ref().and_then(|usage| usage.cache_read) == Some(260));
        ensure!(
            accounting
                .cumulative
                .as_ref()
                .and_then(|usage| usage.cost_usd)
                == Some(0.0123)
        );
        ensure!(
            accounting
                .models
                .get("opus")
                .and_then(|usage| usage.cache_write)
                == Some(40)
        );
        ensure!(
            accounting
                .limit
                .as_ref()
                .and_then(|limit| limit.utilization)
                == Some(0.83)
        );
    }
    let right = cx.read(|cx| view.read(cx).list_state.viewport_bounds().right());
    let click = |offset, top, cx: &mut VisualTestAppContext| {
        cx.simulate_click(
            handle.into(),
            point(right - px(offset), px(top)),
            Modifiers::none(),
        );
    };
    match case {
        "claude-320-zoom" | "opencode-320-zoom" => click(74., 777., cx),
        "claude-960-light" | "opencode-960-light" => click(108., 783., cx),
        _ => click(65., 783., cx),
    }
    recording.frame("usage", 250, cx)?;
    ensure!(
        cx.read(|cx| view.read(cx).details_visible()),
        "usage panel did not open"
    );
    cx.simulate_event(
        handle.into(),
        ScrollEvent {
            position: point(right - px(150.), px(600.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-820.))),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        },
    );
    recording.frame("usage-limits", 200, cx)?;
    if !case.ends_with("-420") {
        return Ok(());
    }
    click(76., 56., cx);
    ensure!(
        !cx.read(|cx| view.read(cx).details_visible()),
        "usage panel did not close"
    );
    ensure!(tools.available && !tools.revoked() && tools.last_read().is_none());
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text(OVERVIEW, window, cx));
            view.send(window, cx);
        });
    })?;
    if open_code {
        opencode::answer_forms(thread, recording, cx)?;
    }
    wait(cx, |cx| {
        thread
            .read(cx)
            .pending_permission_requests()
            .next()
            .is_some()
    })
    .context("IDE approval missing")?;
    recording.frame("ide-approval", 200, cx)?;
    ensure!(
        cx.read(|cx| thread.read(cx).pending_permission_requests().count()) == 1
            && tools.last_read().is_none()
    );
    allow_once(recording, "overview-1", cx)?;
    wait(cx, |cx| {
        thread
            .read(cx)
            .token_usage()
            .and_then(|usage| usage.used_tokens)
            == Some(1015)
    })
    .context("IDE approval click did not return the exact indexed file count")?;
    let read_time = tools
        .last_read()
        .context("approved IDE read was never executed")?;
    recording.frame("ide-read", 150, cx)?;
    recording.click_row("overview-1", 14., cx)?;
    view.update(cx, |view, cx| view.scroll_to_end(cx));
    recording.frame("ide-result", 200, cx)?;
    click(76., 56., cx);
    recording.frame("ide-overview", 150, cx)?;
    click(198., 97., cx);
    recording.frame("ide-tools", 150, cx)?;
    click(46., 536., cx);
    recording.frame("ide-revoke", 150, cx)?;
    ensure!(
        cx.read(|cx| SessionTools::for_thread(thread, cx).is_some_and(|tools| tools.revoked())),
        "IDE revoke click missed"
    );
    click(76., 56., cx);
    fs::write(gate(15)?, [])?;
    wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)
        .context("revoked request not denied")?;
    recording.frame("ide-denied", 300, cx)?;
    ensure!(
        tools.last_read() == Some(read_time)
            && tools.facts.with(|facts| {
                facts.pending.is_empty()
                    && facts.turns.len() == 2
                    && facts.is_final_answer("denied")
                    && facts.tool("overview-2").is_some_and(|tool| {
                        tool.status == agent_servers::session::ToolState::Failed
                    })
            })
    );
    Ok(())
}
