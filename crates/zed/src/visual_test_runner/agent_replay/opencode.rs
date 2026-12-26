use super::{FILES, Recording, acp_v2, gate, wait};
use acp_thread::{AcpThread, AgentThreadEntry, ElicitationStatus};
use agent_servers::{
    NativeCatalog, SessionTools,
    session::{ConnectionState, Delivery, Execution, ToolState},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{Entity, Modifiers, VisualTestAppContext, point, px};
use serde_json::{Value, json};
use std::{fs, time::SystemTime};

pub(super) const MCP_TITLE: &str = "luma07_luma_project_overview_v1";
pub(super) const RECONCILE: u64 = 16;

pub(super) fn provider(display: &str) -> &'static str {
    if display.ends_with("-en") {
        "fixture"
    } else {
        "opencode"
    }
}

fn limit_scope(display: &str) -> &'static str {
    if provider(display) == "opencode" {
        "workspace"
    } else {
        "thirdParty"
    }
}

pub(super) fn session_info(display: &str) -> Value {
    let provider = provider(display);
    let model = |id: &str, name: &str| {
        json!({"id":format!("{provider}/{id}"),"name":name,
            "providerID":provider,"modelID":format!("api-{id}"),"efforts":[],
            "input":["text","image"],"output":["text"],"image":true,"contextWindow":200000,
            "variants":["default","opaque-7"],"defaultVariant":"default"})
    };
    let mut quick = model("quick", "Order Quick");
    quick["speed"] = json!({"base":"base","id":"quick","faster":true});
    json!({
        "sessionId":"sample","version":"2.6.7",
        "capabilities":["model","approval","interrupt","files","terminal","usage","ide-read",
            "mcp","skills","subagents","image","questions","steer"],
        "model":format!("{provider}/lite"),"effort":null,
        "models":[model("lite","Order Lite"),quick,model("base","Order Base")],
        "commands":[{"name":"verify","description":"Review order changes"}],
        "openCode":{"agent":"plan","variant":null,
            "agents":[{"id":"plan","name":"Plan"},{"id":"build","name":"Build"}],
            "mcp":[{"name":"luma07","status":"connected"}],"ideToolName":MCP_TITLE,
            "plugins":["builtin"],"limitScope":limit_scope(display),"limits":null}
    })
}

pub(super) fn configuration(display: &str, params: &Value) -> Result<Value> {
    ensure!(
        params["model"] == format!("{}/quick", provider(display))
            && params["agent"] == "build"
            && params["variant"] == "opaque-7"
            && params.get("fast").is_none()
            && params.get("effort").is_none(),
        "OpenCode did not receive the selected provider, speed, agent and variant"
    );
    Ok(
        json!({"type":"configuration","state":"confirmed","model":params["model"],
        "agent":params["agent"],"variant":params["variant"]}),
    )
}

pub(super) fn accounting(display: &str) -> Result<Value> {
    let limits = if display.ends_with("-zoom") || provider(display) != "opencode" {
        Value::Null
    } else {
        // The details pane also shows time remaining, so keep the sample windows in the future.
        let now = u64::try_from(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_millis(),
        )?;
        let hour = 3_600_000;
        json!({"go":{
            "rolling":{"percent":17,"limited":false,"resetsAt":now + 2 * hour},
            "weekly":{"percent":58,"limited":false,"resetsAt":now + 3 * 24 * hour},
            "monthly":{"percent":72,"limited":false,"resetsAt":now + 14 * 24 * hour}},
            "budgets":[{"limit":40,"spent":9.75,"scope":"combined","per":"set",
                "coverage":"all","shared":true,"resetsAt":now + 14 * 24 * hour}]})
    };
    Ok(
        json!({"type":"accounting","input":700,"output":220,"reasoning":37,
        "cacheRead":260,"cacheWrite":40,"costUsd":0.0123,
        "limitScope":limit_scope(display),"limits":limits}),
    )
}

pub(super) fn verify_catalog(case: &str, catalog: &NativeCatalog) -> Result<()> {
    let info = catalog
        .open_code
        .as_ref()
        .context("missing OpenCode catalog")?;
    let usage = catalog
        .open_code_usage
        .as_ref()
        .context("missing OpenCode accounting")?;
    let model = catalog
        .open_code_model
        .as_ref()
        .context("missing OpenCode model")?;
    ensure!(
        catalog.configuration.lines().next() == Some(ui::t("Confirmed"))
            && info.agent.as_deref() == Some("build")
            && info.variant.as_deref() == Some("opaque-7")
            && model.provider_id == provider(case)
            && model.model_id.as_deref() == Some("api-quick"),
        "the selected model and variant were not confirmed"
    );
    ensure!(
        usage.input == Some(700)
            && usage.output == Some(220)
            && usage.reasoning == Some(37)
            && usage.cache_read == Some(260)
            && usage.cache_write == Some(40)
            && usage.cost_usd == Some(0.0123)
    );
    ensure!(info.limit_scope.as_deref() == Some(limit_scope(case)));
    if case.ends_with("-zoom") || case.ends_with("-en") {
        ensure!(info.limits.is_none(), "unexpected plan quota");
    } else {
        let limits = info.limits.as_ref().context("missing workspace limits")?;
        ensure!(
            limits
                .go
                .as_ref()
                .is_some_and(|go| go.weekly.percent == 58.)
        );
        ensure!(
            limits.budgets.len() == 1
                && limits
                    .budgets
                    .first()
                    .is_some_and(|budget| budget.spent == 9.75)
        );
    }
    Ok(())
}

pub(super) fn capture_delivery(
    label: &str,
    thread: &Entity<AcpThread>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let (number, status, connection, delivery) = if label == "queued" {
        (
            0,
            ui::t("Queued"),
            ConnectionState::Ready,
            Delivery::Accepted,
        )
    } else {
        (
            RECONCILE,
            ui::t("Checking delivery"),
            ConnectionState::Reconnecting,
            Delivery::Delivered,
        )
    };
    wait(cx, |cx| {
        NativeCatalog::for_thread(thread, cx)
            .is_some_and(|catalog| catalog.delivery == Some(status))
    })
    .with_context(|| format!("missing OpenCode {label} status"))?;
    let tools = cx
        .read(|cx| SessionTools::for_thread(thread, cx))
        .context("missing session facts")?;
    tools.facts.with(|facts| -> Result<()> {
        ensure!(facts.connection == connection && facts.execution() == Some(Execution::Running));
        ensure!(
            facts.submissions.get(&1) == Some(&delivery),
            "unexpected {label} receipt"
        );
        ensure!(facts.pending.is_empty() && !facts.can_advance_queue());
        Ok(())
    })?;
    recording.frame(label, 300, cx)?;
    fs::write(gate(number)?, [])?;
    Ok(())
}

pub(super) fn verify_delivery(
    thread: &Entity<AcpThread>,
    recovered: bool,
    cx: &VisualTestAppContext,
) -> Result<()> {
    let tools = cx
        .read(|cx| SessionTools::for_thread(thread, cx))
        .context("missing session facts")?;
    ensure!(cx.read(|cx| {
        NativeCatalog::for_thread(thread, cx)
            .is_some_and(|catalog| catalog.delivery == Some(ui::t("Delivered")))
    }));
    tools.facts.with(|facts| -> Result<()> {
        ensure!(facts.connection == ConnectionState::Ready);
        ensure!(facts.submissions.get(&1) == Some(&Delivery::Delivered));
        if recovered {
            for (index, path) in FILES.iter().enumerate() {
                let read = facts
                    .tool(&format!("read-{index}"))
                    .context("lost read during recovery")?;
                ensure!(
                    read.status == ToolState::Succeeded && read.read_path.as_deref() == Some(*path)
                );
            }
        }
        Ok(())
    })
}

pub(super) fn form(id: &str) {
    let (field, title, answer, text) = if id == "form-1" {
        ("scope", "检查哪个项目？", "project", "当前项目")
    } else {
        ("detail", "检查哪项信息？", "count", "已索引的文件数")
    };
    println!(
        "{}",
        json!({"id":id,"method":"form","params":{
        "turnId":"overview","sessionId":"sample","id":id,"message":"OpenCode",
        "schema":{"type":"object","required":[field],"properties":{(field):{
            "type":"string","title":title,"oneOf":[{"const":answer,"title":text},
                {"const":"skip","title":"跳过检查"}]}}}}})
    );
}

pub(super) fn answer_forms(
    thread: &Entity<AcpThread>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing form view")?;
    for (label, field) in [("form-1", "scope"), ("form-2", "detail")] {
        wait(cx, |cx| {
            let thread = thread.read(cx);
            thread.entries().iter().any(|entry| {
                let AgentThreadEntry::Elicitation(id) = entry else {
                    return false;
                };
                thread.elicitation(id).is_some_and(|(_, form)| {
                    matches!(form.status, ElicitationStatus::Pending { .. })
                        && matches!(&form.request.mode, acp_v2::ElicitationMode::Form(mode)
                            if mode.requested_schema.properties.contains_key(field))
                })
            })
        })
        .with_context(|| format!("missing {label}"))?;
        recording.frame(label, 200, cx)?;
        let bounds = cx.read(|cx| view.read(cx).list_state.viewport_bounds());
        cx.simulate_click(
            recording.handle.into(),
            point(bounds.center().x, bounds.bottom() - px(150.)),
            Modifiers::none(),
        );
        recording.frame(&format!("{label}-selected"), 150, cx)?;
        cx.simulate_click(
            recording.handle.into(),
            point(bounds.right() - px(165.), bounds.bottom() - px(66.)),
            Modifiers::none(),
        );
    }
    Ok(())
}
