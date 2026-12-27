//! Drive isolated runtime protocol fixtures. Token usage is an ordered
//! fence so a slow GPU cannot race ahead of the requested protocol snapshot.
#[path = "agent_replay/acp.rs"]
pub(super) mod acp;
#[path = "agent_replay/ide.rs"]
pub(super) mod ide;
#[path = "agent_replay/opencode.rs"]
mod opencode;
#[path = "agent_replay/sdk.rs"]
pub(super) mod sdk;

use super::{acp_v2, visual_attachment};
use acp_thread::{AcpThread, AgentThreadEntry, MessageKind, ThreadStatus};
use agent_servers::NativeProvider;
use agent_ui::{Agent, AgentPanel, AgentThreadSource, NewThreadChoice};
use anyhow::{Context as _, Result, ensure};
use gpui::{
    App, Entity, Focusable as _, InputEvent as _, Modifiers, ScrollDelta, ScrollEvent,
    ScrollSource, TouchPhase, VisualTestAppContext, WindowHandle, point, px,
};
use image::{
    ImageEncoder as _,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use workspace::{MultiWorkspace, Workspace, dock::PanelSizeState};

const PROMPT: &str = "修复 OrderServiceTest 的空订单失败，并运行单测。";
const DRAFT: &str = "检查空订单的金额计算。";
const COMMAND: &str = "./mvnw -Dtest=OrderServiceTest test";
const FILES: [&str; 4] = [
    "OrderService.java",
    "OrderServiceTest.java",
    "Order.java",
    "pom.xml",
];
const INTRO: [&str; 3] = ["先检查订单逻辑，", "再补空订单用例，", "最后运行指定测试。"];
const CHART: [&str; 3] = [
    "订单校验路径如下。\n\n```mermaid\nflowchart LR\n",
    " A[Order] --> B{Empty}\n B -->|Yes| C[Zero]\n",
    " B -->|No| D[Total]\n```\n\n| 用例 | 结果 |\n|---|---|\n| 空订单 | 通过 |\n| 普通订单 | 通过 |",
];
const RESULT: &str = "已修复空订单金额计算并补充回归用例。模拟测试通过 2 项，失败 0 项。";

fn read_file(index: usize, path: &str, status: &str) -> Value {
    let command = format!("cat {path}");
    json!({"type":"commandExecution","id":format!("read-{index}"),"command":command,
        "commandActions":[{"type":"read","command":command,"name":path,"path":path}],
        "status":status})
}

fn edit() -> Value {
    json!({"type":"fileChange","id":"patch","status":"completed","changes":[
        {"path":"OrderService.java","kind":{"type":"update"},"diff":"@@ -12 +12 @@\n-return amount;\n+return empty ? ZERO : amount;"},
        {"path":"OrderServiceTest.java","kind":{"type":"update"},"diff":"@@ -21 +21 @@\n-assertNull(total);\n+assertEquals(ZERO, total);"}
    ]})
}

fn picture() -> Result<Value> {
    Ok(
        json!({"type":"imageGeneration","id":"preview","status":"completed","result":visual_attachment()?}),
    )
}

fn output(index: usize) -> String {
    match index {
        0 => "[INFO] Running OrderServiceTest\n".into(),
        3 => "[INFO] Tests run: 2, Failures: 0, Errors: 0\n[INFO] BUILD SUCCESS".into(),
        _ => (0..10)
            .map(|line| format!("[DEBUG] order sample {index}-{line}\n"))
            .collect(),
    }
}

fn test_command() -> Value {
    json!({"type":"commandExecution","id":"maven","command":COMMAND,"status":"completed",
        "exitCode":0,"aggregatedOutput":(0..4).map(output).collect::<String>()})
}

pub(super) fn history() -> Result<Value> {
    let mut items = vec![
        json!({"type":"userMessage","id":"request","content":[{"type":"text","text":PROMPT}]}),
        json!({"type":"agentMessage","id":"intro","text":INTRO.concat()}),
    ];
    items.extend(
        FILES
            .iter()
            .enumerate()
            .map(|(index, path)| read_file(index, path, "completed")),
    );
    items.extend([
        edit(),
        test_command(),
        json!({"type":"agentMessage","id":"chart","text":CHART.concat()}),
        picture()?,
        json!({"type":"agentMessage","id":"result","text":RESULT}),
    ]);
    Ok(json!([{"id":"order","status":"completed","itemsView":"full","items":items}]))
}

fn notify(method: &str, mut params: Value) {
    params["threadId"] = json!("sample");
    if params.get("turn").is_none() {
        params["turnId"] = json!("order");
    }
    println!("{}", json!({"method":method,"params":params}));
}

fn fence(number: u64) -> Result<()> {
    notify(
        "thread/tokenUsage/updated",
        json!({"tokenUsage":{"last":{"totalTokens":1000+number,
        "inputTokens":1000,"outputTokens":number},"modelContextWindow":64000}}),
    );
    wait_for_advance(gate(number)?, number)
}

fn wait_for_advance(path: PathBuf, number: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(45);
    while !path.try_exists()? {
        ensure!(Instant::now() < deadline, "replay fence {number} timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn gate(number: u64) -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("HOME")?).join(format!("advance-{number}")))
}

pub(super) fn respond(request: &Value, turns: &mut usize) -> Result<bool> {
    let id = &request["id"];
    if id == "overview-1" {
        let result = &request["result"];
        ensure!(
            result["success"] == true
                && result["contentItems"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("indexedFiles"))
        );
        request_overview("overview-2");
    } else if id == "overview-2" {
        ensure!(request["result"]["success"] == false);
        let mut change = edit();
        change["status"] = json!("inProgress");
        notify("item/started", json!({"item":change}));
        println!(
            "{}",
            json!({"method":"item/fileChange/requestApproval","id":"edit-pair","params":{"threadId":"sample","turnId":"order","itemId":"patch","reason":"修复空订单并调整回归测试"}})
        );
    } else if id == "edit-pair" {
        ensure!(request["result"]["decision"] == "accept");
        notify(
            "turn/diff/updated",
            json!({"diff":"OrderService.java\nOrderServiceTest.java"}),
        );
        commit_patch()?;
    } else if id == "order-check" {
        ensure!(request["result"]["decision"] == "accept");
        notify(
            "item/started",
            json!({"item":{"type":"commandExecution","id":"maven","command":COMMAND,"status":"inProgress"}}),
        );
        for index in 0..4 {
            notify(
                "item/commandExecution/outputDelta",
                json!({"itemId":"maven","delta":output(index)}),
            );
            fence(7 + index as u64)?;
        }
        notify("item/completed", json!({"item":test_command()}));
        for (index, text) in CHART.iter().enumerate() {
            notify(
                "item/agentMessage/delta",
                json!({"itemId":"chart","delta":text}),
            );
            fence(11 + index as u64)?;
        }
        notify("item/completed", json!({"item":picture()?}));
        fence(14)?;
        notify(
            "item/completed",
            json!({"item":{"type":"agentMessage","id":"result","phase":"final_answer","text":RESULT}}),
        );
        notify(
            "turn/completed",
            json!({"turn":{"id":"order","status":"completed"}}),
        );
    } else if request["method"] == "turn/interrupt" {
        println!("{}", json!({"id":id,"result":{}}));
        notify(
            "turn/completed",
            json!({"turn":{"id":request["params"]["turnId"],"status":"interrupted"}}),
        );
    } else if request["method"] == "turn/start" {
        *turns += 1;
        let input = &request["params"]["input"][0]["text"];
        if input == "检查订单逻辑与并行任务" {
            println!(
                "{}",
                json!({"id":id,"result":{"turn":{"id":"order","status":"inProgress"}}})
            );
            notify(
                "item/completed",
                json!({"item":read_file(0,"OrderService.java","completed")}),
            );
            fence(1)?;
            notify(
                "item/completed",
                json!({"item":{"type":"commandExecution","id":"find","status":"completed","command":"rg amount src","cwd":"/fixture/orders","exitCode":0,"durationMs":81,
                "commandActions":[{"type":"search","query":"amount","command":"rg amount src","resultCount":2}],"aggregatedOutput":"OrderService.java:12: amount\nOrderServiceTest.java:21: amount"}}),
            );
            fence(2)?;
            for (tool_id, status) in [("alpha", "running"), ("beta", "running")] {
                notify(
                    "item/started",
                    json!({"item":{"type":"collabAgentToolCall","id":tool_id,"status":"inProgress","tool":"spawnAgent","receiverThreadIds":[tool_id],"agentsStates":{(tool_id):{"status":status}}}}),
                );
            }
            fence(3)?;
            notify(
                "item/completed",
                json!({"item":{"type":"mcpToolCall","id":"code-index","server":"catalog","tool":"lookup","arguments":{"name":"Order","authorization":"private-test-value"},"status":"completed","durationMs":117,"result":{"structuredContent":{"matches":2,"token":"not-to-be-rendered","file":"Order.java"}}}}),
            );
            fence(4)?;
            for (tool_id, status, message) in [
                ("beta", "failed", "索引尚未就绪"),
                ("alpha", "completed", "完成边界检查"),
            ] {
                notify(
                    "item/completed",
                    json!({"item":{"type":"collabAgentToolCall","id":tool_id,"status":"completed","tool":"spawnAgent","receiverThreadIds":[tool_id],"agentsStates":{(tool_id):{"status":status,"message":message}}}}),
                );
            }
            fence(5)?;
            notify(
                "item/completed",
                json!({"item":{"type":"commandExecution","id":"broken","command":"./check --orders","cwd":"/fixture/orders","status":"failed","durationMs":1670,"exitCode":17,"aggregatedOutput":"10%\r50%\r100%\n\u{1b}[31mOrderServiceTest.java:21: failed\u{1b}[0m"}}),
            );
            notify("item/completed", json!({"item":edit()}));
            fence(6)?;
            notify(
                "turn/completed",
                json!({"turn":{"id":"order","status":"completed"}}),
            );
            return Ok(true);
        }
        if input == "first" {
            let source = std::env::temp_dir().join("stop-trace.json");
            ensure!(source.metadata()?.len() <= 8192);
            let trace: Vec<Value> = serde_json::from_slice(&fs::read(source)?)?;
            println!(
                "{}",
                json!({"id":id,"result":{"turn":{"id":"order","status":"inProgress"}}})
            );
            for row in trace {
                let method = row["method"].as_str().context("missing trace method")?;
                ensure!(matches!(
                    method,
                    "item/agentMessage/delta"
                        | "item/completed"
                        | "hook/started"
                        | "hook/completed"
                        | "turn/completed"
                ));
                notify(method, row["params"].clone());
                if method == "hook/started" {
                    fence(1)?;
                }
            }
            return Ok(true);
        }
        if input == "disconnect" {
            std::process::exit(0);
        }
        if input == DRAFT {
            ensure!(
                request["params"]["model"] == "alternate",
                "turn ignored selected model"
            );
        }
        if input == "cancel" || input == DRAFT {
            let turn = format!("stop-{turns}");
            println!(
                "{}",
                json!({"id":id,"result":{"turn":{"id":turn,"status":"inProgress"}}})
            );
            println!(
                "{}",
                json!({"method":"item/agentMessage/delta","params":{"threadId":"sample","turnId":turn,"itemId":turn,"delta":"等待取消"}})
            );
            return Ok(true);
        }
        ensure!(input == PROMPT && request["params"]["sandboxPolicy"]["type"] == "readOnly");
        println!(
            "{}",
            json!({"id":id,"result":{"turn":{"id":"order","status":"inProgress"}}})
        );
        if std::env::current_dir()?.ends_with("orders-native") {
            notify(
                "thread/settings/updated",
                json!({"threadSettings":{"modelProvider":"openai",
                "cwd":std::env::current_dir()?,"model":"test-model","effort":"medium","serviceTier":"priority",
                    "sandboxPolicy":{"type":"readOnly","networkAccess":false},"approvalPolicy":"on-request","approvalsReviewer":"user"}}),
            );
            notify(
                "item/plan/delta",
                json!({"itemId":"formal","delta":"检查空订单"}),
            );
            notify(
                "item/completed",
                json!({"item":{"id":"formal","type":"plan","text":"检查空订单，运行回归测试。"}}),
            );
        }
        notify(
            "turn/plan/updated",
            json!({"plan":[{"step":"检查订单逻辑","status":"inProgress"},{"step":"补用例并验证","status":"pending"}]}),
        );
        if Path::new(".message-phase").try_exists()? {
            notify(
                "item/started",
                json!({"item":{"id":"intro","type":"agentMessage","phase":"commentary","text":""}}),
            );
        }
        for (index, text) in INTRO.iter().enumerate() {
            notify(
                "item/agentMessage/delta",
                json!({"itemId":"intro","delta":text}),
            );
            fence(index as u64 + 1)?;
        }
        if Path::new(".motion").try_exists()? {
            notify(
                "item/completed",
                json!({"item":{"type":"agentMessage","id":"intro","phase":"commentary","text":"先检查订单逻辑，再补空订单用例，最后运行指定单测。"}}),
            );
        }
        for (index, path) in FILES.iter().enumerate() {
            notify(
                "item/started",
                json!({"item":read_file(index,path,"inProgress")}),
            );
        }
        fence(4)?;
        for (index, path) in FILES.iter().enumerate().rev() {
            notify(
                "item/completed",
                json!({"item":read_file(index,path,"completed")}),
            );
        }
        fence(5)?;
        if std::env::current_dir()?.ends_with("orders-native") {
            request_overview("overview-1");
        } else {
            commit_patch()?;
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn request_overview(id: &str) {
    println!(
        "{}",
        json!({"id":id,"method":"item/tool/call","params":{
            "threadId":"sample","turnId":"order","callId":id,"namespace":null,
            "tool":"luma_project_overview_v1","arguments":{}
        }})
    );
}

fn commit_patch() -> Result<()> {
    notify("item/completed", json!({"item":edit()}));
    fence(6)?;
    println!(
        "{}",
        json!({"id":"order-check","method":"item/commandExecution/requestApproval",
            "params":{"threadId":"sample","turnId":"order","itemId":"maven","cwd":"/fixture/orders",
                "command":COMMAND,"reason":"在合成项目中运行订单测试。"}})
    );
    Ok(())
}

fn wait(cx: &mut VisualTestAppContext, ready: impl Fn(&App) -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        if cx.read(&ready) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "replay state timed out");
        std::thread::yield_now();
    }
}

fn selected_line(workspace: &Workspace, cx: &App) -> Option<u32> {
    use language::ToPointUtf16 as _;
    let editor = workspace.active_item_as::<editor::Editor>(cx)?;
    let editor = editor.read(cx);
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().start, cx)?;
    Some(anchor.to_point_utf16(buffer.read(cx)).row + 1)
}

struct Recording<'a> {
    handle: WindowHandle<MultiWorkspace>,
    panel: Entity<AgentPanel>,
    output: &'a Path,
    trace: fs::File,
    start: Instant,
    elapsed: u64,
    continuous: bool,
    previous_capture: Option<image::RgbaImage>,
    encoded: Vec<u8>,
}

impl Recording<'_> {
    fn frame(&mut self, label: &str, delay: u64, cx: &mut VisualTestAppContext) -> Result<()> {
        if !self.continuous {
            return self.capture(label, delay, cx);
        }
        let stop = match label {
            "input" => 600,
            "first" => 1300,
            "more" => 1850,
            "plan" => 2600,
            "working" => 3350,
            "reads" => 4100,
            "changes" => 4750,
            "expand" => 4950,
            "expanded" => 5600,
            "approval" => 7300,
            "output" => 7800,
            "command" => 8950,
            "stream" => 9700,
            "scroll-up" => 10300,
            "reading" => 10900,
            "late-output" => 11500,
            "open-code" => 12100,
            "open-chart" => 12700,
            "chart" => 13400,
            "late-image" => 15000,
            "bottom" => 17100,
            "complete" => 20000,
            _ => anyhow::bail!("unknown motion stage {label}"),
        };
        let first = self.elapsed;
        self.capture(label, 16, cx)?;
        while self.elapsed < stop {
            let step = if self.elapsed - first < 200 { 32 } else { 100 };
            self.capture("hold", step.min(stop - self.elapsed), cx)?;
        }
        Ok(())
    }

    fn capture(&mut self, label: &str, delay: u64, cx: &mut VisualTestAppContext) -> Result<()> {
        self.elapsed += delay;
        let start = Instant::now();
        cx.advance_clock(Duration::from_millis(delay));
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        let work = start.elapsed().as_micros();
        let state = cx.read(|cx| {
            let panel = self.panel.read(cx);
            let Some(view) = panel.active_thread_view(cx) else {
                if self.output.ends_with("acp-420") && panel.active_thread_is_draft(cx) {
                    let agent = panel.active_conversation_view()?.read(cx).agent_key();
                    return Some(json!({"agent":agent.id().to_string(),
                        "localDraft":panel.editor_text(panel.active_thread_id(cx)?, cx).is_some(),
                        "connected":panel.connection_store().read(cx).entry(agent).is_some()}));
                }
                return None;
            };
            let view = view.read(cx);
            let list = &view.list_state;
            let top = list.logical_scroll_top();
            let thread = view.thread.read(cx);
            // A draft has no transcript list yet. The composer uses the dock's
            // size until the first message is laid out.
            let width = if thread.entries().is_empty() {
                view.workspace
                    .upgrade()
                    .and_then(|workspace| {
                        workspace.read(cx).panel_size_state::<AgentPanel>(cx)?.size
                    })
                    .unwrap_or_else(|| list.viewport_bounds().size.width)
            } else {
                list.viewport_bounds().size.width
            };
            let tools = thread
                .entries()
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    let AgentThreadEntry::ToolCall(tool) = entry else {
                        return None;
                    };
                    let top = list
                        .bounds_for_item(index)
                        .map(|bounds| f32::from(bounds.top()));
                    Some(json!([index, tool.id.0, format!("{:?}", tool.kind()), top]))
                })
                .collect::<Vec<_>>();
            let mut state = json!({
                "entries": thread.entries().len(), "views": view.timeline_renders,
                "rows": view.entry_renders.get(), "width": f32::from(width),
                "item": top.item_ix, "offset": f32::from(top.offset_in_item),
                "following": list.is_following_tail(), "tools": tools
            });
            if self.output.ends_with("acp-420") || self.output.ends_with("ide-420") {
                state["resources"] = json!(
                    agent_servers::resources::status(&view.thread, cx)
                        .entries
                        .len()
                );
                state["agent"] = json!(thread.connection().agent_id().to_string());
                if let Some(tools) = agent_servers::AcpIdeTools::for_thread(&view.thread, cx) {
                    state["ide"] = json!({"status":format!("{:?}",tools.status()),
                        "read":tools.last_read().is_some()});
                }
            }
            Some(state)
        });
        let name = format!("{:05}-{label}", self.elapsed);
        let time = self.start.elapsed().as_millis();
        let pixels = cx.capture_screenshot(self.handle.into())?;
        let readback = start.elapsed().as_micros();
        // Read back every scheduled frame. Reduced motion can leave hundreds
        // of identical frames, and PNG encoding competes with the live fixture.
        if !self.previous_capture.as_ref().is_some_and(|previous| {
            previous.dimensions() == pixels.dimensions() && previous.as_raw() == pixels.as_raw()
        }) {
            self.encoded.clear();
            PngEncoder::new_with_quality(&mut self.encoded, CompressionType::Fast, FilterType::Sub)
                .write_image(
                    &pixels,
                    pixels.width(),
                    pixels.height(),
                    image::ExtendedColorType::Rgba8,
                )?;
            self.previous_capture = self.continuous.then_some(pixels);
        }
        fs::File::create_new(self.output.join(format!("{name}.png")))?.write_all(&self.encoded)?;
        let row = json!({"frame":name,"script_ms":self.elapsed,"wall_ms":time,"tick_us":work,
            "through_capture_us":readback,"state":state});
        writeln!(self.trace, "{row}")?;
        println!("{row}");
        Ok(())
    }

    fn click_row(&self, id: &str, offset: f32, cx: &mut VisualTestAppContext) -> Result<()> {
        let position = cx
            .read(|cx| {
                let view = self.panel.read(cx).active_thread_view(cx)?;
                let view = view.read(cx);
                let (index, _) = view
                    .thread
                    .read(cx)
                    .tool_call(&acp_v2::ToolCallId::new(id.to_owned()))?;
                let bounds = view.list_state.bounds_for_item(index)?;
                let x = if id == "read-0" && self.output.ends_with("group-2") {
                    bounds.left() + px(78.)
                } else {
                    bounds.center().x
                };
                Some(point(x, bounds.top() + px(offset)))
            })
            .with_context(|| format!("unmeasured tool {id}"))?;
        cx.simulate_click(self.handle.into(), position, Modifiers::none());
        cx.run_until_parked();
        Ok(())
    }
}

pub(super) fn measure_resources(label: &str) -> Result<()> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()?;
    ensure!(output.status.success(), "RSS sample failed");
    let kib = std::str::from_utf8(&output.stdout)?.trim().parse::<u64>()?;
    println!("{label} rss_kib={kib}");
    Ok(())
}

pub(super) fn run(
    case: &str,
    native_provider: Option<NativeProvider>,
    output: &Path,
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    panel: Entity<AgentPanel>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    measure_resources("ready")?;
    let layout_width = case
        .strip_prefix("layout-")
        .and_then(|rest| rest.split_once('-'))
        .map(|(width, _)| width.parse::<f32>())
        .transpose()?;
    let sdk = native_provider.filter(|provider| *provider != NativeProvider::Codex);
    let acp = native_provider.is_none();
    let sdk_420 = sdk.is_some() && case.ends_with("-420");
    let mixed_width = case
        .strip_prefix("mixed-")
        .or_else(|| case.strip_prefix("claude-"))
        .or_else(|| case.strip_prefix("opencode-"))
        .and_then(|suffix| suffix.split('-').next())
        .map(|width| width.parse::<f32>())
        .transpose()?;
    if !case.starts_with("wide-") {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.set_agent_mode(false, window, cx);
                workspace.focus_panel::<AgentPanel>(window, cx);
                workspace.set_panel_size_state::<AgentPanel>(
                    PanelSizeState {
                        size: Some(px(layout_width.or(mixed_width).unwrap_or(420.))),
                        flex: None,
                    },
                    window,
                    cx,
                );
            })
        })?;
    }
    cx.run_until_parked();
    let mut recording = Recording {
        handle,
        panel: panel.clone(),
        output,
        trace: fs::File::create_new(output.join("frames.jsonl"))?,
        start: Instant::now(),
        elapsed: 0,
        continuous: case.starts_with("motion-"),
        previous_capture: None,
        encoded: Vec::new(),
    };
    if case == "legacy-420" {
        recording.frame("choose", 400, cx)?;
        cx.simulate_click(handle.into(), point(px(854.), px(494.)), Modifiers::none());
        recording.frame("menu", 200, cx)?;
        cx.simulate_click(handle.into(), point(px(702.), px(315.)), Modifiers::none());
        recording.frame("dismissed", 150, cx)?;
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| panel.preview_history_fixture(window, cx))
        })??;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if cx.update_window(handle.into(), |_, window, cx| {
                workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
            })? {
                break;
            }
            ensure!(Instant::now() < deadline, "archive dialog did not appear");
            std::thread::yield_now();
        }
        recording.frame("history", 450, cx)?;
        ensure!(
            cx.read(|cx| {
                let panel = panel.read(cx);
                let store = panel.connection_store().read(cx);
                panel.active_conversation_view().is_none()
                    && store.entry(&Agent::LegacyHistory).is_none()
                    && NativeProvider::ALL
                        .into_iter()
                        .all(|provider| store.entry(&Agent::NativeRuntime(provider)).is_none())
            }),
            "preview opened a session"
        );
        cx.simulate_click(handle.into(), point(px(829.), px(114.)), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_input(handle.into(), "幂等键");
        recording.frame("search", 250, cx)?;
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| panel.finish_fixture_search(window, cx))
        })??;
        recording.frame("review", 200, cx)?;
        cx.simulate_click(handle.into(), point(px(833.), px(572.)), Modifiers::none());
        cx.run_until_parked();
        cx.dispatch_action(handle.into(), menu::SelectNext);
        recording.frame("target", 200, cx)?;
        cx.dispatch_action(handle.into(), menu::Confirm);
        cx.run_until_parked();
        recording.frame("handoff", 300, cx)?;
        ensure!(
            cx.read(|cx| {
                let panel = panel.read(cx);
                panel
                    .active_thread_id(cx)
                    .and_then(|id| panel.editor_text(id, cx))
                    .as_deref()
                    == Some("请补一条响应丢失后，使用相同幂等键重试的测试。")
                    && panel.active_thread_is_draft(cx)
                    && panel
                        .connection_store()
                        .read(cx)
                        .entry(&Agent::NativeRuntime(NativeProvider::Codex))
                        .is_none()
            }),
            "unexpected handoff content or a runtime was started"
        );
        return Ok(());
    }
    if case.ends_with("-login") {
        recording.frame("login", 400, cx)?;
        cx.simulate_click(handle.into(), point(px(715.), px(724.)), Modifiers::none());
        cx.simulate_input(handle.into(), DRAFT);
        cx.simulate_keystrokes(handle.into(), "enter");
        ensure!(
            cx.read(|cx| panel.read(cx).active_thread_view(cx).is_none()),
            "login draft initiated a session"
        );
        return recording.frame("local-draft", 200, cx);
    }
    if acp {
        acp::choose(&mut recording, cx)?;
    }
    let view = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("missing session draft")?;
    let thread = cx.read(|cx| view.read(cx).thread.clone());
    if case == "ide-420" {
        return ide::run(&thread, &workspace, &mut recording, cx);
    }
    if case.starts_with("meter-") {
        return measure_motion(case.ends_with("reduced"), &thread, &mut recording, cx);
    }
    if matches!(
        case,
        "wide-reading" | "mixed-540-reading" | "mixed-320-reading"
    ) {
        use gpui::{AppContext as _, Bounds, UpdateGlobal as _, WindowBounds, WindowOptions, size};
        use settings::{Settings as _, SettingsStore};
        use theme_settings::ThemeSettings;

        let wide = case == "wide-reading";
        thread.update(cx, |thread, cx| {
            thread.set_provisional_title("技术选型".into(), cx);
            thread.upsert_user_message(
                acp_v2::UserMessage::new("reading-request").content(vec!["介绍一下项目的技术栈。".into()]),
                cx,
            )?;
            thread.upsert_assistant_message(acp_v2::AgentMessage::new("stack").content(vec![
                "### 技术栈\n\n桌面应用与命令行共享核心逻辑，界面负责展示项目和运行结果。\n\n| 模块 | 技术选型 |\n| --- | --- |\n| 桌面端 | Tauri 2 + React + TypeScript |\n| 核心引擎 | Rust + Tokio |\n| 本地存储 | SQLite |\n| AI 接口 | MCP / STDIO |\n| 命令行 | 独立 CLI |\n\n后续可以接入更多服务。".into()
            ]),cx)
        })?;
        recording.frame("default", 450, cx)?;
        handle.update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.toggle_options_menu(&agent_ui::ToggleOptionsMenu, window, cx)
            });
        })?;
        recording.frame("menu", 200, cx)?;
        let preferences = super::open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(930.), px(800.)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    settings_ui::SettingsWindow::test_with_workspace(Some(handle), window, cx)
                })
            },
        )?;
        cx.run_until_parked();
        // Use the actual menu hit target, with the settings window already
        // open offscreen so this test never activates a desktop window.
        cx.simulate_click(
            handle.into(),
            point(px(if wide { 1240. } else { 950. }), px(293.)),
            Modifiers::none(),
        );
        let capture_preferences = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(300));
            preferences.update(cx, |_, window, _| window.refresh())?;
            cx.run_until_parked();
            cx.capture_screenshot(preferences.into())?
                .save(output.join(format!("{name}.png")))?;
            Ok(())
        };
        capture_preferences("preferences", cx)?;
        ensure!(
            preferences.update(cx, |settings, _, _| settings.chat_appearance_visible())?,
            "the panel menu did not open chat appearance"
        );
        if case == "mixed-540-reading" {
            let file = paths::settings_file();
            let home = PathBuf::from(std::env::var_os("HOME").context("fixture home")?);
            ensure!(
                home.ends_with("fixture")
                    && home.starts_with(std::env::temp_dir().canonicalize()?)
                    && file.starts_with(&home)
                    && !file.try_exists()?,
                "reading controls require a fresh isolated settings directory"
            );
            fs::create_dir_all(paths::config_dir())?;
            // The visual fixture normally sets fixed docking only in memory.
            // Persist it too so the first file-backed edit keeps this panel width.
            fs::File::create_new(file)?.write_all(
                br#"{"ui_font_size":16,"buffer_font_size":15,"agent":{"flexible":false}}"#,
            )?;
            cx.simulate_click(
                preferences.into(),
                point(px(884.), px(276.)),
                Modifiers::none(),
            );
            wait(cx, |cx| {
                ThemeSettings::get_global(cx).agent_panel_font_size(cx) == px(15.)
            })
            .context("the IDE size stepper did not update the live chat")?;
            let saved: serde_json::Value = serde_json::from_slice(&fs::read(file)?)?;
            ensure!(
                saved["agent_panel_font_size"].as_f64() == Some(15.)
                    && saved["buffer_font_size"].as_f64() == Some(15.)
                    && saved["agent"]["flexible"] == false
                    && saved.get("agent_buffer_font_size").is_none(),
                "the setting did not persist independently"
            );
            capture_preferences("preferences-step", cx)?;
            recording.frame("step", 200, cx)?;
        }
        let apply = |limit: bool, cx: &mut VisualTestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |content| {
                        content.theme.agent_panel_font_size = Some(13_f32.into());
                        content.theme.agent_ui_font_size = Some(18_f32.into());
                        content.theme.agent_buffer_font_size = Some(15_f32.into());
                        let agent = content.agent.get_or_insert_default();
                        agent.limit_content_width = Some(limit);
                        agent.max_content_width = Some(settings::PixelSetting(440.));
                        agent.workspace_content_width = Some(settings::PixelSetting(1000.));
                    });
                });
            });
            cx.run_until_parked();
            view.update(cx, |view, cx| view.scroll_to_end(cx));
        };
        apply(true, cx);
        recording.frame("custom", 350, cx)?;
        ensure!(
            cx.read(|cx| {
                let theme = ThemeSettings::get_global(cx);
                theme.agent_panel_font_size(cx) == px(13.)
                    && theme.agent_ui_font_size(cx) == px(18.)
                    && agent_settings::AgentSettings::get_global(cx).content_width(wide)
                        == Some(px(if wide { 1000. } else { 440. }))
            }),
            "chat preferences not applied"
        );
        capture_preferences("preferences-custom", cx)?;
        apply(false, cx);
        recording.frame("unlimited", 350, cx)?;
        ensure!(cx.read(|cx| {
            agent_settings::AgentSettings::get_global(cx)
                .content_width(wide)
                .is_none()
        }));
        capture_preferences("preferences-unlimited", cx)?;
        preferences.update(cx, |_, window, _| window.remove_window())?;
        return Ok(());
    }
    if case == "group-3" {
        thread.update(cx, |thread, cx| {
            thread.set_provisional_title("订单校验".into(), cx);
            thread.upsert_user_message(
                acp_v2::UserMessage::new("rich-request")
                    .content(vec!["列出修复方案和检查结果。".into()]),
                cx,
            )
        })?;
        let message = |key: &str, body: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            thread.update(cx, |thread, cx| {
                thread.upsert_assistant_message(
                    acp_v2::AgentMessage::new(key.to_owned()).content(vec![body.to_owned().into()]),
                    cx,
                )
            })?;
            cx.run_until_parked();
            view.update(cx, |view, cx| view.scroll_to_end(cx));
            Ok(())
        };
        message(
            "prose",
            r#"## 空订单 · Edge cases

- [x] **校验金额**
  - 保留 `BigDecimal` 精度 👩🏽‍💻
- [ ] [核对来源](https://example.invalid/orders)

> 文件位于 `C:\Orders\src\OrderService.java`。

---

[未闭合链接](https://example.invalid/partial"#,
            cx,
        )?;
        recording.frame("prose", 300, cx)?;
        message(
            "code",
            "~~~rust\nfn total(items: &[i32]) -> i32 {\n    items.iter().sum()",
            cx,
        )?;
        recording.frame("draft-fence", 175, cx)?;
        message(
            "code",
            "~~~rust\nfn total(items: &[i32]) -> i32 {\n    items.iter().sum()\n}\n~~~",
            cx,
        )?;
        recording.frame("code", 175, cx)?;
        let table = r#"| 情况 | 期望值 | Reference | 观察 | 负责人 | 说明 |
| --- | ---: | --- | --- | --- | --- |
| 空订单 | 0 | `a\|b` | 已核对 | | 无商品 |
| BigDecimal | 102.50 | [detail](https://example.invalid/detail) | 等待 | 审核 | 长行不应改变消息区宽度 |
| 未完成"#;
        message("table", table, cx)?;
        recording.frame("table-tail", 200, cx)?;
        message("table", &format!("{table} | 0 | | | | |"), cx)?;
        recording.frame("table", 220, cx)?;
        message(
            "chart",
            "~~~mermaid\nflowchart LR\n A[Order] --> B{Empty?}",
            cx,
        )?;
        recording.frame("chart-source", 200, cx)?;
        message(
            "chart",
            "~~~mermaid\nflowchart LR\n A[Order] --> B{Empty?}\n B --> C[Zero]\n B --> D[Sum]\n~~~",
            cx,
        )?;
        recording.frame("chart", 500, cx)?;
        message("invalid", "~~~mermaid\nbad diagram\n~~~", cx)?;
        recording.frame("invalid", 450, cx)?;
        let sample = super::scaled_attachment(60)?;
        thread.update(cx, |thread, cx| {
            thread.upsert_assistant_message(
                acp_v2::AgentMessage::new("media").content(vec![
                    acp_v2::ContentBlock::Image(acp_v2::ImageContent::new(
                        visual_attachment()?,
                        "image/png",
                    )),
                    acp_v2::ContentBlock::Image(acp_v2::ImageContent::new(sample, "image/png")),
                    acp_v2::ContentBlock::Image(acp_v2::ImageContent::new("YWJj", "image/png")),
                ]),
                cx,
            )
        })?;
        cx.run_until_parked();
        view.update(cx, |view, cx| view.scroll_to_end(cx));
        recording.frame("image", 500, cx)?;
        let previous = cx.update_window(handle.into(), |_, window, cx| window.focused(cx))?;
        cx.simulate_click(handle.into(), point(px(769.), px(423.)), Modifiers::none());
        recording.frame("gallery", 150, cx)?;
        let gallery = cx
            .read(|cx| {
                workspace
                    .read(cx)
                    .active_modal::<workspace::ImageInspector>(cx)
            })
            .context("thumbnail did not open the gallery")?;
        let position =
            |cx: &VisualTestAppContext| cx.read(|cx| gallery.read(cx).gallery_position());
        ensure!(
            position(cx) == (0, 2, false),
            "unexpected decoded gallery {:?}",
            position(cx)
        );
        cx.simulate_keystrokes(handle.into(), "right 1");
        recording.frame("original", 150, cx)?;
        ensure!(
            position(cx) == (1, 2, true),
            "original size did not follow the selected image"
        );
        cx.simulate_keystrokes(handle.into(), "=");
        recording.frame("original-plus", 100, cx)?;
        ensure!(position(cx).0 == 1 && cx.read(|cx| gallery.read(cx).zoom()) == 1.5);
        cx.simulate_keystrokes(handle.into(), "-");
        recording.frame("original-minus", 100, cx)?;
        ensure!(position(cx) == (1, 2, true));
        cx.simulate_keystrokes(handle.into(), "0 left =");
        recording.frame("zoom", 150, cx)?;
        ensure!(position(cx) == (0, 2, false) && cx.read(|cx| gallery.read(cx).zoom()) > 1.);
        cx.simulate_keystrokes(handle.into(), "0 cmd-c");
        recording.frame("fit", 150, cx)?;
        ensure!(cx.read(|cx| gallery.read(cx).zoom()) == 1.);
        ensure!(cx.read_from_clipboard().is_some_and(|item| item.entries().iter().any(|entry| {
            matches!(entry, gpui::ClipboardEntry::Image(image) if image.bytes().starts_with(b"\x89PNG"))
        })), "image clipboard did not receive a PNG");
        cx.simulate_keystrokes(handle.into(), "escape");
        recording.frame("return", 150, cx)?;
        ensure!(cx.read(|cx| {
            workspace
                .read(cx)
                .active_modal::<workspace::ImageInspector>(cx)
                .is_none()
        }));
        ensure!(
            cx.update_window(handle.into(), |_, window, cx| window.focused(cx))? == previous,
            "gallery did not restore focus"
        );
        return Ok(());
    }

    if case == "group-2" {
        thread.update(cx, |thread, cx| {
            thread.set_provisional_title("检查订单逻辑".into(), cx)
        });
        let result = thread.update(cx, |thread, cx| {
            thread.send(vec!["检查订单逻辑与并行任务".into()], cx)
        });
        for (number, label) in (1u64..).zip([
            "navigation",
            "search",
            "parallel",
            "extension",
            "child-error",
            "patch",
        ]) {
            wait(cx, |cx| {
                thread
                    .read(cx)
                    .token_usage()
                    .and_then(|usage| usage.used_tokens)
                    == Some(1000 + number)
            })
            .with_context(|| format!("missing {label}"))?;
            recording.frame(label, 150, cx)?;
            if number == 1 || number == 2 || number == 4 || number == 5 {
                let key = match number {
                    1 => "read-0",
                    2 => "find",
                    4 => "code-index",
                    _ => "beta",
                };
                recording.click_row(key, 14., cx)?;
                recording.frame(&format!("{label}-details"), 120, cx)?;
                recording.click_row(key, 14., cx)?;
                cx.run_until_parked();
            }
            fs::write(gate(number)?, [])?;
        }
        wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)?;
        use futures::FutureExt as _;
        result.now_or_never().context("tool fixture receipt")??;
        let tools = cx
            .read(|cx| agent_servers::SessionTools::for_thread(&thread, cx))
            .context("session tools")?;
        tools.facts.with(|facts| -> Result<()> {
            use agent_servers::session::ToolKind;
            ensure!(matches!(facts.tool("beta").map(|tool|&tool.kind), Some(ToolKind::Subagent{children,..}) if children.iter().any(|(_,state)|state=="failed")));
            ensure!(facts.tool("broken").and_then(|tool|tool.exit_code)==Some(17));
            ensure!(facts.tool("find").and_then(|tool|tool.result_count)==Some(2));
            let structured = format!("{:?}",facts.tool("code-index").context("structured result")?);
            ensure!(!structured.contains("private-test-value") && !structured.contains("not-to-be-rendered"),"unmasked structured field");
            Ok(())
        })?;
        recording.click_row("broken", 14., cx)?;
        recording.frame("failed-output", 150, cx)?;
        view.update(cx, |view, cx| view.scroll_to_end(cx));
        recording.frame("targets", 150, cx)?;
        recording.click_row("patch", 14., cx)?;
        recording.frame("hunks", 150, cx)?;
        for (offset, line) in [(38., 12), (60., 21)] {
            recording.click_row("patch", offset, cx)?;
            wait(cx, |cx| selected_line(workspace.read(cx), cx) == Some(line))
                .with_context(|| format!("select hunk line {line}"))?;
            recording.frame(&format!("line-{line}"), 150, cx)?;
        }
        return Ok(());
    }
    if case == "group-1" {
        let submit = |id: &str, text: String, cx: &mut VisualTestAppContext| {
            thread.update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new(id.to_string()).content(vec![text.into()]),
                    cx,
                )
            })
        };
        let plan = |advance: bool, cx: &mut VisualTestAppContext| {
            thread.update(cx, |thread, cx| {
                use acp_v2::{PlanEntryPriority::Medium, PlanEntryStatus::*};
                thread.upsert_plan_items(
                    acp_v2::PlanItems::new(
                        "order-plan",
                        vec![
                            acp_v2::PlanEntry::new(
                                "核对订单逻辑",
                                Medium,
                                if advance { Completed } else { InProgress },
                            ),
                            acp_v2::PlanEntry::new(
                                "补空订单断言",
                                Medium,
                                if advance { InProgress } else { Pending },
                            ),
                            acp_v2::PlanEntry::new("执行单元测试并核对退出码", Medium, Pending),
                        ],
                    ),
                    None,
                    cx,
                );
            })
        };
        thread.update(cx, |thread, cx| {
            thread.set_provisional_title("检查空订单".into(), cx)
        });
        submit("orders", PROMPT.into(), cx)?;
        cx.run_until_parked();
        recording.frame("prompt", 350, cx)?;
        thread.update(cx, |thread, cx| {
            thread.upsert_thought(
                acp_v2::AgentThought::new("public")
                    .content(vec!["核对公开的测试失败摘要与空订单分支。".into()]),
                cx,
            )
        })?;
        recording.frame("summary", 175, cx)?;
        cx.simulate_click(handle.into(), point(px(720.), px(221.)), Modifiers::none());
        recording.frame("public-summary", 150, cx)?;
        cx.simulate_click(handle.into(), point(px(720.), px(221.)), Modifiers::none());
        cx.run_until_parked();
        thread.update(cx, |thread, cx| {
            thread.upsert_assistant_message(
                acp_v2::AgentMessage::new("reply").content(vec![
                    "空订单需要返回 **0**。\n\n先核对现有断言，再运行测试。".into(),
                ]),
                cx,
            )
        })?;
        plan(false, cx);
        recording.frame("answer", 200, cx)?;
        cx.simulate_click(handle.into(), point(px(720.), px(679.)), Modifiers::none());
        recording.frame("plan-open", 150, cx)?;
        plan(true, cx);
        recording.frame("plan-updated", 200, cx)?;
        ensure!(
            cx.read(|cx| view.read(cx).plan_expanded),
            "plan disclosure did not survive an update"
        );
        cx.simulate_click(handle.into(), point(px(1018.), px(590.)), Modifiers::none());
        cx.run_until_parked();
        let copy = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .context("missing copied plan")?;
        ensure!(
            copy.contains("[x] 核对订单逻辑") && copy.contains("[>] 补空订单断言"),
            "plan copy did not use live state"
        );
        recording.frame("copied-plan", 125, cx)?;
        submit(
            "long",
            "复核各个渠道的空值策略、精度与四舍五入逻辑。".repeat(32),
            cx,
        )?;
        view.update(cx, |view, cx| view.scroll_to_end(cx));
        recording.frame("long-input", 300, cx)?;
        let last_bounds = |cx: &VisualTestAppContext| {
            cx.read(|cx| {
                let list = &view.read(cx).list_state;
                list.bounds_for_item(thread.read(cx).entries().len().checked_sub(1)?)
            })
            .context("long input was not measured")
        };
        let folded = last_bounds(cx)?;
        cx.simulate_click(
            handle.into(),
            point(px(934.), folded.bottom() - px(51.)),
            Modifiers::none(),
        );
        recording.frame("unfolded-input", 150, cx)?;
        ensure!(
            last_bounds(cx)?.size.height > folded.size.height,
            "disclosure did not expand"
        );
        view.update(cx, |view, cx| view.scroll_to_end(cx));
        cx.run_until_parked();
        cx.simulate_click(
            handle.into(),
            point(px(934.), last_bounds(cx)?.bottom() - px(51.)),
            Modifiers::none(),
        );
        recording.frame("refolded-input", 150, cx)?;
        ensure!(
            last_bounds(cx)?.size.height == folded.size.height,
            "input height not restored"
        );
        ensure!(cx.read(|cx| {
            thread
                .read(cx)
                .plan()
                .is_some_and(|plan| plan.stats().completed == 1)
        }));
        return Ok(());
    }
    if layout_width.is_some() {
        recording.frame("empty", 400, cx)?;
        for open in [true, false] {
            cx.update_window(handle.into(), |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.toggle_new_thread_menu(&agent_ui::ToggleNewThreadMenu, window, cx)
                });
            })?;
            cx.run_until_parked();
            if open {
                recording.frame("menu", 150, cx)?;
            }
        }
        cx.update_window(handle.into(), |_, window, cx| {
            view.read(cx)
                .message_editor
                .focus_handle(cx)
                .focus(window, cx);
        })?;
        cx.run_until_parked();
        cx.simulate_input(handle.into(), DRAFT);
        cx.run_until_parked();
        recording.frame("chinese", 200, cx)?;
        if case.ends_with("-luma") {
            cx.dispatch_action(handle.into(), zed_actions::agent::ToggleModelSelector);
            cx.run_until_parked();
        } else {
            cx.update_window(handle.into(), |_, window, cx| -> Result<()> {
                let config = view
                    .read(cx)
                    .config_options_view
                    .clone()
                    .context("missing controls")?;
                ensure!(
                    config.update(cx, |config, cx| config.toggle_category_picker(
                        acp_v2::SessionConfigOptionCategory::Model,
                        window,
                        cx
                    ))
                );
                Ok(())
            })??;
        }
        // Popovers acquire focus on the second frame after deployment.
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        recording.frame("models", 200, cx)?;
        cx.dispatch_action(handle.into(), menu::SelectLast);
        cx.run_until_parked();
        cx.dispatch_action(handle.into(), menu::Confirm);
        cx.run_until_parked();
        recording.frame("selected", 250, cx)?;
        let selected = cx.read(|cx| {
            view.read(cx)
                .config_options_view
                .as_ref()
                .and_then(|config| {
                    config
                        .read(cx)
                        .selected_id(acp_v2::SessionConfigOptionCategory::Model)
                })
        });
        ensure!(
            selected.as_deref() == Some("alternate"),
            "unexpected model: {selected:?}"
        );
        ensure!(
            cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == DRAFT,
            "draft was changed by the model selector"
        );
        let permission = cx.read(|cx| view.read(cx).permission_dropdown_handle.clone());
        cx.update_window(handle.into(), |_, window, cx| permission.show(window, cx))?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        recording.frame("permissions", 200, cx)?;
        ensure!(permission.is_deployed(), "permission picker failed to open");
        cx.dispatch_action(handle.into(), menu::Cancel);
        cx.run_until_parked();
        ensure!(
            !permission.is_deployed(),
            "permission picker failed to close"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.send(window, cx))
        })?;
        wait(cx, |cx| thread.read(cx).entries().len() >= 2)?;
        recording.frame("active", 250, cx)?;
        if case == "layout-420-dark" {
            cx.simulate_input(handle.into(), "再检查负数");
            recording.frame("queue-and-stop", 125, cx)?;
            let anchor = cx.read(|cx| view.read(cx).list_state.logical_scroll_top());
            cx.simulate_click(handle.into(), point(px(988.), px(56.)), Modifiers::none());
            recording.frame("drawer", 175, cx)?;
            ensure!(
                cx.read(|cx| view.read(cx).details_visible()),
                "details button did not open"
            );
            cx.simulate_click(handle.into(), point(px(988.), px(56.)), Modifiers::none());
            recording.frame("back", 175, cx)?;
            ensure!(!cx.read(|cx| view.read(cx).details_visible()));
            ensure!(cx.update_window(handle.into(), |_, window, cx| {
                view.read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            })?);
            let current = cx.read(|cx| view.read(cx).list_state.logical_scroll_top());
            ensure!(
                current.item_ix == anchor.item_ix
                    && current.offset_in_item == anchor.offset_in_item
            );
            ensure!(cx.read(|cx| view.read(cx).message_editor.read(cx).text(cx)) == "再检查负数");
        }
        let cancelled = thread.update(cx, |thread, cx| thread.cancel(cx));
        wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)?;
        use futures::FutureExt as _;
        cancelled.now_or_never().context("cancel receipt")??;
        if case == "layout-420-luma" {
            let open = cx
                .update_window(handle.into(), |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        let tree = workspace.project().read(cx).visible_worktrees(cx).next()?;
                        let path: std::sync::Arc<util::rel_path::RelPath> =
                            util::rel_path::rel_path("orders.txt").into();
                        let target: project::ProjectPath = (tree.read(cx).id(), path).into();
                        Some(workspace.open_path(target, None, true, window, cx))
                    })
                })?
                .context("missing active project")?;
            cx.background_executor.allow_parking();
            let result = cx.foreground_executor.block_test(open);
            cx.background_executor.forbid_parking();
            result?;
            cx.run_until_parked();
            let editor = cx.read(|cx| view.read(cx).message_editor.clone());
            cx.update_window(handle.into(), |_, window, cx| {
                editor.update(cx, |editor, cx| editor.set_text("核对订单金额", window, cx));
                editor.focus_handle(cx).focus(window, cx);
            })?;
            recording.frame("source", 150, cx)?;
            cx.simulate_click(handle.into(), point(px(711.), px(783.)), Modifiers::none());
            recording.frame("snapshot", 200, cx)?;
            let payload = editor.update(cx, |editor, cx| editor.contents(false, cx));
            let (blocks, _) = cx.foreground_executor.block_test(payload)?;
            ensure!(blocks.iter().any(|block| matches!(block,acp_v2::ContentBlock::Text(text) if text.text.contains("Return zero for the total."))),"expected active file snapshot");
            cx.simulate_click(handle.into(), point(px(783.), px(694.)), Modifiers::none());
            recording.frame("preview", 200, cx)?;
            cx.simulate_click(handle.into(), point(px(711.), px(783.)), Modifiers::none());
            recording.frame("removed", 175, cx)?;
            let payload = editor.update(cx, |editor, cx| editor.contents(false, cx));
            ensure!(
                cx.foreground_executor.block_test(payload)?.0.len() == 1,
                "unselected context leaked"
            );
            cx.update_window(handle.into(), |_, window, cx| {
                editor.update(cx, |editor, cx| editor.set_text("", window, cx));
                editor.focus_handle(cx).focus(window, cx);
            })?;
            cx.run_until_parked();
            cx.simulate_input(handle.into(), "/");
            recording.frame("slash", 350, cx)?;
        }
        return Ok(());
    }
    if case == "recorded" {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.message_editor
                    .update(cx, |editor, cx| editor.set_text("first", window, cx));
                view.send(window, cx);
            })
        })?;
        wait(cx, |cx| {
            thread
                .read(cx)
                .token_usage()
                .and_then(|usage| usage.used_tokens)
                == Some(1001)
        })?;
        recording.frame("stop-hook", 150, cx)?;
        fs::write(gate(1)?, [])?;
        wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)?;
        recording.frame("result", 300, cx)?;
        let session = cx
            .read(|cx| agent_servers::SessionTools::for_thread(&thread, cx))
            .context("session")?;
        ensure!(session.facts.with(|state|state.turns.last().is_some_and(|turn|
            turn.state==agent_servers::session::Execution::Succeeded && turn.hooks.get("stop").is_some_and(|status|status=="completed")
            && turn.items.get("answer").is_some_and(|item|matches!(&item.content,agent_servers::session::Content::Text{text,..} if text=="ready")))));
        return Ok(());
    }
    if !case.contains('-') {
        return stress(case, &thread, &workspace, &mut recording, cx);
    }
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text(PROMPT, window, cx))
        })
    })?;
    recording.frame("input", 300, cx)?;
    if sdk.is_some() {
        sdk::select_settings(case, &mut recording, cx)?;
    } else if acp {
        acp::select_settings(&mut recording, cx)?;
    }
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| view.send(window, cx))
    })?;
    if sdk == Some(NativeProvider::OpenCode) {
        opencode::capture_delivery("queued", &thread, &mut recording, cx)?;
    }
    for (number, label) in (1u64..).zip([
        "first",
        "more",
        "plan",
        "working",
        "reads",
        "changes",
        "output",
        "stream",
        "reading",
        "late-output",
        "open-code",
        "open-chart",
        "chart",
        "late-image",
    ]) {
        if sdk == Some(NativeProvider::OpenCode) && number == 5 {
            opencode::capture_delivery("reconciling", &thread, &mut recording, cx)?;
        }
        if number == 6 && case == "wide-native" {
            for label in ["ide-approval", "ide-revoke", "edit-approval"] {
                wait(cx, |cx| {
                    thread
                        .read(cx)
                        .pending_permission_requests()
                        .next()
                        .is_some()
                })
                .with_context(|| format!("missing {label}"))?;
                recording.frame(label, 125, cx)?;
                if label == "ide-revoke" {
                    cx.update(|cx| {
                        agent_servers::SessionTools::for_thread(&thread, cx)
                            .context("missing tools")?
                            .toggle(cx)
                    })?;
                } else {
                    thread.update(cx, |thread, cx| -> Result<()> {
                        let id = thread
                            .pending_permission_requests()
                            .next()
                            .context("approval was lost")?
                            .id;
                        thread.select_permission_option(id, "allow".into(), cx);
                        Ok(())
                    })?;
                }
            }
        }
        if number == 7 {
            wait(cx, |cx| {
                thread
                    .read(cx)
                    .pending_permission_requests()
                    .next()
                    .is_some()
            })
            .context("approval")?;
            recording.frame("approval", 200, cx)?;
            if acp {
                recording.click_row("maven", 139., cx)?;
            } else if sdk_420 {
                sdk::allow_once(&recording, "maven", cx)?;
            } else {
                thread.update(cx, |thread, cx| -> Result<()> {
                    let id = thread
                        .pending_permission_requests()
                        .next()
                        .context("no request")?
                        .id;
                    thread.select_permission_option(id, "allow".into(), cx);
                    Ok(())
                })?;
            }
        }
        wait(cx, |cx| {
            thread
                .read(cx)
                .token_usage()
                .and_then(|usage| usage.used_tokens)
                == Some(1000 + number)
        })
        .with_context(|| format!("waiting for {label}"))?;
        if sdk == Some(NativeProvider::OpenCode) && matches!(number, 1 | 5) {
            opencode::verify_delivery(&thread, number == 5, cx)?;
        }
        recording.frame(label, 100, cx)?;
        if number == 1 && !case.starts_with("wide-") {
            let width = cx.read(|cx| view.read(cx).list_state.viewport_bounds().size.width);
            ensure!(
                (f32::from(width) - mixed_width.unwrap_or(420.)).abs() <= 2.,
                "sidebar width {width:?}"
            );
        }
        if number == 6 {
            recording.click_row("read-0", 16., cx)?;
            recording.frame("expand", 50, cx)?;
            recording.frame("expanded", 125, cx)?;
            if case == "narrow-targets" || sdk_420 || acp {
                let changes = if acp {
                    [("edit-0", 15.), ("edit-1", 15.)]
                } else if sdk_420 {
                    [("edit-0", 38.), ("edit-1", 38.)]
                } else {
                    [("patch", 38.), ("patch", 60.)]
                };
                for ((key, offset), name) in changes.into_iter().zip(FILES) {
                    recording.click_row(key, offset, cx)?;
                    wait(cx, |cx| {
                        let workspace = workspace.read(cx);
                        let line = if key == "edit-0" { 12 } else { 21 };
                        let expected = workspace.project().read(cx).find_project_path(name, cx);
                        expected.is_some()
                            && (!acp || selected_line(workspace, cx) == Some(line))
                            && workspace
                                .active_item(cx)
                                .and_then(|item| item.project_path(cx))
                                == expected
                    })
                    .with_context(|| format!("open {name}"))?;
                    recording.frame(name, 100, cx)?;
                }
            }
            view.update(cx, |view, cx| view.scroll_to_end(cx));
        }
        if number == 7 {
            recording.click_row("maven", 16., cx)?;
            recording.frame("command", 100, cx)?;
        }
        if number == 8 {
            let position = cx.read(|cx| view.read(cx).list_state.viewport_bounds().center());
            cx.update_window(handle.into(), |_, window, cx| {
                window.dispatch_event(
                    ScrollEvent {
                        position,
                        delta: ScrollDelta::Pixels(point(px(0.), px(340.))),
                        modifiers: Modifiers::none(),
                        touch_phase: TouchPhase::Moved,
                        source: ScrollSource::Pointer,
                    }
                    .to_platform_input(),
                    cx,
                );
            })?;
            recording.frame("scroll-up", 100, cx)?;
        }
        if number == 14 {
            if recording.continuous || case == "narrow-targets" || sdk.is_some() || acp {
                let bounds = cx.read(|cx| view.read(cx).list_state.viewport_bounds());
                let focused =
                    cx.update_window(handle.into(), |_, window, cx| window.focused(cx))?;
                cx.simulate_click(
                    handle.into(),
                    point(bounds.right() - px(72.), bounds.bottom() + px(15.)),
                    Modifiers::none(),
                );
                cx.run_until_parked();
                ensure!(
                    cx.read(|cx| view.read(cx).list_state.is_following_tail()),
                    "latest button did not re-engage tail"
                );
                ensure!(
                    cx.update_window(handle.into(), |_, window, cx| window.focused(cx))? == focused,
                    "reading changed keyboard focus"
                );
            } else {
                view.update(cx, |view, cx| view.scroll_to_end(cx));
            }
            recording.frame("bottom", 200, cx)?;
        }
        fs::write(gate(number)?, [])?;
    }
    wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle).context("finish")?;
    recording.frame("complete", 450, cx)?;
    if acp {
        return acp::verify(&thread, &workspace, &mut recording, cx);
    }
    if let Some(provider) = sdk {
        return sdk::verify(case, provider, &thread, &mut recording, cx);
    }
    if case == "group-4" {
        for (target, x) in [("patch", 887.), ("maven", 693.)] {
            cx.simulate_click(handle.into(), point(px(x), px(652.)), Modifiers::none());
            recording.frame(&format!("review-{target}"), 175, cx)?;
            ensure!(
                cx.read(|cx| {
                    let view = view.read(cx);
                    thread
                        .read(cx)
                        .tool_call(&acp_v2::ToolCallId::new(target.to_owned()))
                        .is_some_and(|(index, _)| {
                            view.list_state
                                .bounds_for_item(index)
                                .is_some_and(|bounds| {
                                    bounds.size.height > px(85.)
                                        && bounds.top() < view.list_state.viewport_bounds().bottom()
                                })
                        })
                }),
                "turn action did not reveal {target}"
            );
            view.update(cx, |view, cx| view.scroll_to_end(cx));
            cx.run_until_parked();
        }
        for status in [
            acp_v2::CompactionStatus::InProgress,
            acp_v2::CompactionStatus::Completed,
        ] {
            let completed = status == acp_v2::CompactionStatus::Completed;
            thread.update(cx, |thread, cx| {
                let mut change = acp_v2::CompactionUpdate::new("context").status(status);
                if completed {
                    change = change.summary(vec!["保留订单校验逻辑与测试结论。".into()]);
                }
                thread.upsert_context_compaction_update(change, cx);
            });
            view.update(cx, |view, cx| view.scroll_to_end(cx));
            recording.frame(if completed { "compacted" } else { "compacting" }, 175, cx)?;
        }
        let last = cx
            .read(|cx| {
                let thread = thread.read(cx);
                let view = view.read(cx);
                view.list_state
                    .bounds_for_item(thread.entries().len().checked_sub(1)?)
            })
            .context("missing compaction")?;
        cx.simulate_click(
            handle.into(),
            point(last.center().x, last.top() + px(17.)),
            Modifiers::none(),
        );
        recording.frame("summary", 175, cx)?;
        ensure!(
            cx.read(|cx| {
                let thread = thread.read(cx);
                thread
                    .entries()
                    .iter()
                    .filter(|entry| matches!(entry, AgentThreadEntry::ContextCompaction(_)))
                    .count()
                    == 1
                    && view
                        .read(cx)
                        .list_state
                        .bounds_for_item(thread.entries().len() - 1)
                        .is_some_and(|bounds| bounds.size.height > last.size.height)
            }),
            "summary not opened"
        );
    }
    let tools = cx
        .read(|cx| agent_servers::SessionTools::for_thread(&thread, cx))
        .context("no session facts")?;
    let instance = tools.facts.with(|state| state.scope.instance);
    tools.facts.with(|state|->Result<()>{
        use agent_servers::session::{Content,Execution};
        let turn=state.turns.last().context("missing order turn")?;
        ensure!(state.pending.is_empty() && turn.state==Execution::Succeeded);
        ensure!(turn.plan.as_ref().is_some_and(|plan|plan.steps.len()==2));
        ensure!(matches!(turn.items.get("patch").map(|item|&item.content),Some(Content::Tool(tool)) if tool.changes.len()==2));
        ensure!(matches!(turn.items.get("maven").map(|item|&item.content),Some(Content::Tool(tool)) if tool.exit_code==Some(0)));
        ensure!(turn.final_message_seen);
        Ok(())
    })?;
    if recording.continuous {
        ensure!(cx.read(|cx| cx.reduce_motion()) == case.ends_with("reduced"));
        return Ok(());
    }
    if case == "wide-native" {
        ensure!(tools.revoked());
        let click = |x, y, cx: &mut VisualTestAppContext| {
            cx.simulate_click(handle.into(), point(px(x), px(y)), Modifiers::none())
        };
        click(1104., 778., cx);
        cx.run_until_parked();
        recording.frame("model-settings", 150, cx)?;
        click(947., 657., cx);
        recording.frame("tiers", 200, cx)?;
        cx.dispatch_action(handle.into(), menu::Cancel);
        cx.run_until_parked();
        click(1380., 58., cx);
        recording.frame("overview", 200, cx)?;
        click(1170., 395., cx);
        recording.frame("operations", 175, cx)?;
        click(1130., 425., cx);
        wait(cx, |cx| view.read(cx).has_session_history_page())
            .context("read-only history page")?;
        recording.frame("history-picker", 250, cx)?;
        click(1260., 58., cx);
        recording.frame("connections", 200, cx)?;
        let revoked = |cx: &App| {
            agent_servers::SessionTools::for_thread(&thread, cx)
                .is_some_and(|tools| tools.revoked())
        };
        click(1380., 545., cx);
        recording.frame("ask-again", 125, cx)?;
        let allowed = !cx.read(revoked);
        click(1380., 545., cx);
        recording.frame("revoke-control", 125, cx)?;
        let withdrawn = cx.read(revoked);
        click(1130., 545., cx);
        recording.frame("check-connection", 150, cx)?;
        click(1328., 58., cx);
        recording.frame("checks", 150, cx)?;
        click(1195., 58., cx);
        recording.frame("usage", 200, cx)?;
        ensure!(allowed && withdrawn, "IDE access controls were not reached");
        ensure!(
            cx.read(|cx| view.read(cx).has_session_history_page()),
            "read-only history page"
        );
        let catalog = cx
            .read(|cx| agent_servers::NativeCatalog::for_thread(&thread, cx))
            .context("catalog")?;
        ensure!(
            catalog
                .quota
                .as_ref()
                .is_some_and(|quota| quota.buckets.len() == 2)
        );
        click(1408., 541., cx);
        wait(cx, |cx| {
            agent_servers::NativeCatalog::for_thread(&thread, cx)
                .and_then(|catalog| catalog.quota)
                .is_some_and(|quota| {
                    !quota.loading
                        && quota
                            .windows
                            .iter()
                            .any(|window| window.used_percent == 33.)
                })
        })?;
        recording.frame("refreshed", 180, cx)?;
        click(1380., 58., cx);
    }
    let original = cx
        .read(|cx| panel.read(cx).active_thread_id(cx))
        .context("thread ID")?;
    let dirs = cx.read(|cx| thread.read(cx).work_dirs().cloned());
    cx.update_window(handle.into(), |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.test_close_external_thread(original, window, cx)
        })
    })?;
    wait(cx, |cx| {
        panel
            .read(cx)
            .conversation_view_for_id(&original, cx)
            .is_none()
    })
    .context("close")?;
    cx.update_window(handle.into(), |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.load_agent_thread(
                Agent::NativeRuntime(NativeProvider::Codex),
                original,
                dirs,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            )
        })
    })?;
    wait(cx, |cx| {
        panel
            .read(cx)
            .active_agent_thread(cx)
            .is_some_and(|current| {
                current != thread && current.read(cx).tool_call(&"maven".into()).is_some()
            })
    })
    .context("reopen")?;
    recording.frame("reopened", 450, cx)?;
    let current = cx
        .read(|cx| panel.read(cx).active_agent_thread(cx))
        .context("restored session")?;
    let restored_tools = cx
        .read(|cx| agent_servers::SessionTools::for_thread(&current, cx))
        .context("no replay snapshot")?;
    ensure!(
        !restored_tools.revoked()
            && restored_tools.facts.with(|state| {
                state.scope.instance != instance
                    && state.pending.is_empty()
                    && state.turns.len() == 1
                    && state
                        .turns
                        .first()
                        .is_some_and(|turn| turn.origin == agent_servers::session::Origin::History)
            })
    );
    ensure!(
        cx.update(|cx| tools.toggle(cx)).is_err(),
        "stale authority accepted"
    );
    let restored = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("restored draft")?;
    cx.update_window(handle.into(), |_, window, cx| {
        restored.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text("disconnect", window, cx));
            view.send(window, cx);
        })
    })?;
    wait(cx, |cx| {
        restored.read(cx).thread.read(cx).is_observation_closed()
            || restored.read(cx).thread.read(cx).had_error()
    })
    .context("disconnect")?;
    recording.frame("error", 450, cx)?;
    ensure!(
        cx.read(|cx| panel
            .read(cx)
            .active_conversation_view()
            .is_some_and(|view| view.read(cx).has_saved_input())),
        "disconnect before confirmation must preserve the submitted draft"
    );
    if case == "group-4" {
        cx.simulate_click(handle.into(), point(px(985.), px(100.)), Modifiers::none());
        recording.frame("offline-history", 150, cx)?;
        ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .active_item_as::<editor::Editor>(cx)
                .is_some_and(|editor| {
                    let editor = editor.read(cx);
                    editor.read_only(cx)
                        && editor.text(cx).contains(RESULT)
                        && !editor.text(cx).contains("disconnect")
                })),
            "missing read-only public responses"
        );
        cx.simulate_click(handle.into(), point(px(1047.), px(706.)), Modifiers::none());
        recording.frame("diagnostic", 150, cx)?;
        let message = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .context("no diagnostic")?;
        ensure!(
            message.starts_with(&format!(
                "Luma\ncategory={}\nplatform={}-{}\nreason=",
                ui::t("Connection lost"),
                std::env::consts::OS,
                std::env::consts::ARCH
            )) && message.lines().count() == 4
                && !message.contains("orders")
                && !message.contains("disconnect\n"),
            "expected safe diagnostic"
        );
        cx.simulate_click(handle.into(), point(px(1004.), px(706.)), Modifiers::none());
        wait(cx, |cx| {
            panel.read(cx).active_agent_thread(cx).is_some_and(|live| {
                live != current && live.read(cx).tool_call(&"maven".into()).is_some()
            })
        })
        .context("reconnect")?;
        recording.frame("reconnected", 300, cx)?;
        ensure!(
            cx.read(
                |cx| panel.read(cx).active_agent_thread(cx).is_some_and(|live| {
                    let thread = live.read(cx);
                    thread.status() == ThreadStatus::Idle
                        && thread
                            .entries()
                            .iter()
                            .filter(|entry| entry.user_message().is_some())
                            .count()
                            == 1
                })
            ),
            "unconfirmed message sent on recovery"
        );
    }
    Ok(())
}

fn stress(
    case: &str,
    thread: &Entity<AcpThread>,
    workspace: &Entity<Workspace>,
    recording: &mut Recording,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let mut samples = fs::File::create_new(recording.output.join("samples.jsonl"))?;
    let iterations = match case {
        "stream" => 120,
        "switch" => 12,
        "cancel" => 10,
        "parallel" => 24,
        "history" => 10,
        "burst" | "output" => 1,
        _ => anyhow::bail!("unknown replay {case}"),
    };
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("timeline")?;
    let mut probe = std::env::var_os("LUMA_CAPTURE_FRAME_TIMES")
        .map(|_| FrameProbe::new(recording.output, recording.handle))
        .transpose()?;
    let mut previous = Instant::now();
    for index in 0..iterations {
        if case == "stream" && index % 6 == 0 {
            thread.update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new(format!("sample-{index}"))
                        .content(vec!["核对金额".into()]),
                    cx,
                )
            })?;
            cx.run_until_parked();
        }
        if let Some(probe) = probe.as_mut() {
            probe.drain(index, "setup")?;
        }
        let start = Instant::now();
        match case {
            "cancel" => {
                let count = cx.read(|cx| thread.read(cx).entries().len());
                let submitted =
                    thread.update(cx, |thread, cx| thread.send(vec!["cancel".into()], cx));
                wait(cx, |cx| thread.read(cx).entries().len() >= count + 2)
                    .context("cancel start")?;
                let cancelled = thread.update(cx, |thread, cx| thread.cancel(cx));
                wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)
                    .context("cancel end")?;
                use futures::FutureExt as _;
                cancelled.now_or_never().context("cancel receipt")??;
                submitted.now_or_never().context("prompt receipt")??;
            }
            "switch" => {
                let provider = NativeProvider::ALL
                    .get(index % 3)
                    .copied()
                    .context("provider")?;
                cx.update_window(recording.handle.into(), |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        NewThreadChoice::NativeRuntime(provider).open(
                            workspace,
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                    })
                })?;
                cx.run_until_parked();
                ensure!(
                    cx.read(|cx| recording
                        .panel
                        .read(cx)
                        .active_conversation_view()
                        .is_some_and(
                            |view| view.read(cx).agent_key() == &Agent::NativeRuntime(provider)
                        )),
                    "wrong runtime"
                );
            }
            _ => thread.update(cx, |thread, cx| -> Result<()> {
                match case {
                    "history" => {
                        for row in index * 100..(index + 1) * 100 {
                            thread.upsert_user_message(
                                acp_v2::UserMessage::new(format!("user-{row}"))
                                    .content(vec![format!("核对第 {row} 项").into()]),
                                cx,
                            )?;
                            thread.upsert_assistant_message(
                                acp_v2::AgentMessage::new(format!("reply-{row}"))
                                    .content(vec!["已完成订单检查。".into()]),
                                cx,
                            )?;
                        }
                    }
                    "burst" => thread.upsert_assistant_message(
                        acp_v2::AgentMessage::new("burst")
                            .content(vec!["Order total = 0\n".repeat(6400).into()]),
                        cx,
                    )?,
                    "output" => thread.upsert_local_tool_call(
                        acp_v2::ToolCallUpdate::new("log")
                            .title(COMMAND)
                            .kind(acp_v2::ToolKind::Execute)
                            .status(acp_v2::ToolCallStatus::InProgress)
                            .content(vec![acp_v2::ToolCallContent::Content(Box::new(
                                acp_v2::Content::new("[DEBUG] order\n".repeat(10000)),
                            ))]),
                        cx,
                    )?,
                    "parallel" => {
                        let number = if index < 12 { index } else { 23 - index };
                        thread.upsert_local_tool_call(
                            acp_v2::ToolCallUpdate::new(format!("tool-{number}"))
                                .title(format!("cat Order{number}.java"))
                                .kind(acp_v2::ToolKind::Read)
                                .status(if index < 12 {
                                    acp_v2::ToolCallStatus::InProgress
                                } else {
                                    acp_v2::ToolCallStatus::Completed
                                }),
                            cx,
                        )?;
                    }
                    _ => thread.append_message_chunk(
                        MessageKind::Assistant,
                        acp_v2::ContentChunk::new(
                            "计算金额。".into(),
                            format!("answer-{}", index / 6),
                        ),
                        cx,
                    )?,
                }
                Ok(())
            })?,
        }
        cx.advance_clock(Duration::from_micros(16667));
        cx.update_window(recording.handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })?;
        cx.run_until_parked();
        let end = Instant::now();
        let row = cx.read(|cx| {
            let view = view.read(cx);
            json!({"index":index,"work_us":(end-start).as_micros(),"interval_us":(end-previous).as_micros(),
            "first_chunk":case=="stream" && index%6==0,
            "rows":view.entry_renders.get(),"views":view.timeline_renders,"entries":thread.read(cx).entries().len()})
        });
        writeln!(samples, "{row}")?;
        previous = end;
        if let Some(probe) = probe.as_mut() {
            probe.drain(index, "event")?;
        }
        if case == "output" {
            let open = Instant::now();
            recording.click_row("log", 16., cx)?;
            println!("expand_output_us={}", open.elapsed().as_micros());
        }
        if case == "switch" && index < 3 || case == "parallel" && index == 11 {
            recording.frame(&format!("{case}-{index}"), 100, cx)?;
        }
    }
    if case == "history" {
        ensure!(cx.read(|cx| thread.read(cx).entries().len() == 2000));
    }
    recording.frame(case, 450, cx)
}

// Use GPUI's per-window draw events. An injected event can be coalesced into
// an existing update, or cause several separate draws before the queue settles.
struct FrameProbe {
    target: gpui::WindowId,
    current: Vec<(Instant, Instant)>,
    collector: gpui::profiler::FrameTimingCollector,
    started: Instant,
    last_draw: Option<Instant>,
    file: fs::File,
    restore: bool,
}

impl FrameProbe {
    fn new(output: &Path, window: WindowHandle<MultiWorkspace>) -> Result<Self> {
        let file = fs::File::create_new(output.join("draws.jsonl"))?;
        let restore = gpui::profiler::set_trace_enabled(true);
        Ok(Self {
            target: gpui::AnyWindowHandle::from(window).window_id(),
            current: Vec::new(),
            collector: gpui::profiler::FrameTimingCollector::new(),
            started: Instant::now(),
            last_draw: None,
            file,
            restore,
        })
    }

    fn drain(&mut self, index: usize, source: &str) -> Result<Option<Instant>> {
        self.current.clear();
        let mut last = None;
        for event in self.collector.collect_unseen() {
            let gpui::profiler::FrameEvent::Draw(frame) = event else {
                continue;
            };
            if frame.window_id != self.target {
                continue;
            }
            self.current.push((frame.draw_start, frame.draw_end));
            let end = frame.draw_end;
            let row = json!({"index":index,"source":source,
                "at_us":end.saturating_duration_since(self.started).as_micros(),
                "draw_us":end.saturating_duration_since(frame.draw_start).as_micros(),
                "layout_us":frame.phases.request_layout.as_micros(),
                "prepaint_us":frame.phases.prepaint.as_micros(),
                "paint_us":frame.phases.paint.as_micros(),
                "interval_us":self.last_draw.map(|time|end.saturating_duration_since(time).as_micros()),
                "invalidations":frame.invalidations
            });
            writeln!(self.file, "{row}")?;
            self.last_draw = Some(end);
            last = Some(end);
        }
        Ok(last)
    }
}

impl Drop for FrameProbe {
    fn drop(&mut self) {
        if self.restore {
            gpui::profiler::set_trace_enabled(false);
        }
    }
}

fn measure_motion(
    reduced: bool,
    thread: &Entity<AcpThread>,
    recording: &mut Recording,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(cx.read(|cx| cx.reduce_motion()) == reduced);
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("active view")?;
    // Keep a genuine in-progress fixture turn until all visible deltas settle.
    let submitted = thread.update(cx, |thread, cx| thread.send(vec!["cancel".into()], cx));
    wait(cx, |cx| thread.read(cx).entries().len() >= 2)?;
    let mut file = fs::File::create_new(recording.output.join("ticks.jsonl"))?;
    let mut probe = FrameProbe::new(recording.output, recording.handle)?;
    let mut previous = Instant::now();
    let mut logical = 0;
    let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    view.update(cx, |view, _| {
        let observed = observed.clone();
        view.observe_visible_reply = Some(std::rc::Rc::new(move |id, source| {
            observed.borrow_mut().push((id, source, Instant::now()));
        }));
    });
    for attempt in 0..20 {
        let key = format!("meter-{attempt}");
        thread.update(cx, |thread, cx| {
            thread.upsert_user_message(
                acp_v2::UserMessage::new(format!("prompt-{attempt}"))
                    .content(vec!["核对订单金额".into()]),
                cx,
            )
        })?;
        cx.run_until_parked();
        probe.drain(attempt, "setup")?;
        let mut expected = String::new();
        let burst = "逐项核对订单金额、折扣与精度。".repeat(9);
        for tick in 0..25 {
            let mut delta = match tick {
                0 => "核对金额。",
                2 => "检查空订单，",
                4 => "保留原始精度。",
                6 => &burst,
                _ => "",
            };
            let replacement = attempt == 19 && tick == 8;
            if replacement {
                delta = "已核对空订单与有效金额。";
                expected.clear();
            }
            expected.push_str(delta);
            let gap = if attempt == 18 && tick == 9 { 96 } else { 16 };
            observed.borrow_mut().clear();
            let start = Instant::now();
            let mut merged = 0;
            if !delta.is_empty() {
                thread.update(cx, |thread, cx| -> Result<()> {
                    if replacement {
                        thread.upsert_assistant_message(
                            acp_v2::AgentMessage::new(key.clone())
                                .content(vec![delta.to_owned().into()]),
                            cx,
                        )?;
                    } else {
                        thread.append_message_chunk(
                            MessageKind::Assistant,
                            acp_v2::ContentChunk::new(delta.to_owned().into(), key.clone()),
                            cx,
                        )?;
                    }
                    merged = start.elapsed().as_micros();
                    Ok(())
                })?;
            }
            logical += gap;
            cx.advance_clock(Duration::from_millis(gap));
            let callbacks = cx.update_window(recording.handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
            let end = Instant::now();
            let arrival = start.duration_since(probe.started).as_micros();
            let latest = probe.drain(attempt * 25 + tick, "tick")?;
            let (source, display, parsed, visible, views, rows, painted) =
                cx.read(|cx| -> Result<_> {
                    let entries = thread.read(cx).entries();
                    let Some(AgentThreadEntry::AssistantMessage(answer)) = entries.last() else {
                        anyhow::bail!("missing answer")
                    };
                    let Some(acp_thread::AssistantMessageChunk::Message { block, .. }) =
                        answer.chunks.last()
                    else {
                        anyhow::bail!("missing output")
                    };
                    let entity = block.markdowns().last().context("Markdown")?;
                    let body = entity.read(cx);
                    // A simulation tick may contain multiple draws or none. Only
                    // acknowledge text observed inside the target window's draw.
                    let painted = observed.borrow().iter().find_map(|(id, text, at)| {
                        if *id != entity.entity_id() || text.as_ref() != expected.as_str() {
                            return None;
                        }
                        probe
                            .current
                            .iter()
                            .find(|(begin, end)| begin <= at && at <= end)
                            .map(|(_, end)| end.duration_since(probe.started).as_micros())
                    });
                    let raw = block
                        .source_blocks()
                        .iter()
                        .filter_map(|block| match block {
                            acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    ensure!(raw == expected, "source differs at {attempt}/{tick}");
                    let view = view.read(cx);
                    let viewport = view.list_state.viewport_bounds();
                    let visible = view
                        .list_state
                        .bounds_for_item(entries.len() - 1)
                        .is_some_and(|bounds| {
                            bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()
                        });
                    Ok((
                        raw.len(),
                        body.source().len(),
                        body.parsed_markdown_snapshot().source().len(),
                        visible,
                        view.timeline_renders,
                        view.entry_renders.get(),
                        painted,
                    ))
                })?;
            if tick == 24 {
                ensure!(
                    source == parsed && source == display,
                    "not caught up at {attempt}"
                );
            }
            let row = json!({"matched_draw_us":painted,"attempt":attempt,"tick":tick,"time_ms":logical,"clock_step":gap,
                "arrival_us":arrival,"merge_us":merged,"work_us":(end-start).as_micros(),
                "interval_us":(end-previous).as_micros(),
                "draw_end_us":latest.map(|draw|draw.duration_since(probe.started).as_micros()),
                "source_bytes":source,"display_bytes":display,"parsed_bytes":parsed,
                "visible":visible,"callbacks":callbacks,"rows":rows,"views":views
            });
            writeln!(file, "{row}")?;
            previous = end;
        }
    }
    drop(probe);
    recording.frame("output", 100, cx)?;
    let cancelled = thread.update(cx, |thread, cx| thread.cancel(cx));
    wait(cx, |cx| thread.read(cx).status() == ThreadStatus::Idle)?;
    use futures::FutureExt as _;
    cancelled.now_or_never().context("cancel receipt")??;
    submitted.now_or_never().context("submit receipt")??;
    recording.frame("idle", 500, cx)
}
