use super::{
    domain::{Event, NativeCommand, SessionInfo},
    wire::Wire,
};
use acp_thread::{PromptSample, TurnProgress};
use anyhow::{Context as _, Result, bail, ensure};
use collections::HashSet;
use futures::channel::oneshot;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn string(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Missing native field {key}"))
}

pub(super) async fn initialize(wire: &mut Wire, version: &str) -> Result<String> {
    // The granular approval policy used for full access needs experimentalApi.
    // Negotiation happens once, before the user can select a permission mode.
    match handshake(wire, version, true).await {
        Err(error)
            if error
                .downcast_ref::<super::wire::Rejection>()
                .is_some_and(|error| error.code == -32602) =>
        {
            handshake(wire, version, false).await
        }
        result => result,
    }
}

pub(super) async fn initialize_login(wire: &mut Wire, version: &str) -> Result<()> {
    handshake(wire, version, false).await?;
    Ok(())
}

async fn handshake(wire: &mut Wire, version: &str, experimental_api: bool) -> Result<String> {
    let result = wire
        .call(
            "initialize",
            json!({
                "clientInfo": {"name":"luma","title":"Luma","version":version},
                "capabilities":{"experimentalApi":experimental_api,"requestAttestation":false}
            }),
        )
        .await?;
    wire.write(json!({"method":"initialized"})).await?;
    wire.experimental = experimental_api;
    let agent = string(&result, "userAgent")?;
    Ok(agent
        .split_whitespace()
        .next()
        .and_then(|value| value.split_once('/'))
        .map_or("unknown", |(_, version)| version)
        .to_owned())
}

#[cfg(test)]
pub(super) use super::auth::login_details;
pub(super) use super::auth::{Account, account, parse_account};

pub(super) fn supports_sample(version: &str) -> bool {
    at_least(version, 164)
}

pub(super) fn at_least(version: &str, minimum_minor: u32) -> bool {
    let mut parts = version.split('.');
    let numeric = |part: &str| {
        if !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        part.parse::<u32>().ok()
    };
    parts.next() == Some("0")
        && parts
            .next()
            .and_then(numeric)
            .is_some_and(|minor| minor >= minimum_minor)
        && parts.next().and_then(numeric).is_some()
        && parts.next().is_none()
}

pub(super) struct Sample {
    pub request_id: u64,
    pub reply: oneshot::Sender<PromptSample>,
    pub deadline: Instant,
    turn_id: String,
    // Keep the request local until the account check succeeds. Both RPCs
    // use control IDs so a slow optional request cannot hold up turn/start.
    pending_params: Option<Value>,
}

impl Sample {
    pub async fn start(
        wire: &mut Wire,
        session: &str,
        turn_id: String,
        prompt: String,
        effort: String,
        reply: oneshot::Sender<PromptSample>,
        interrupt_on_cancel: bool,
    ) -> Option<Self> {
        if !wire.can_probe()
            || reply.is_canceled()
            || prompt.trim().is_empty()
            || prompt.len() > 16 * 1024
            || !matches!(effort.as_str(), "low" | "medium" | "high")
        {
            return None;
        }
        let request_id = wire
            .control("account/read", json!({"refreshToken": false}))
            .await
            .ok()?;
        let mut params = json!({
            "threadId": session,
            "expectedTurnId": turn_id,
            "prompt": format!("Do not call tools or modify files. {prompt}"),
            "turnTrigger": "automation",
            "effort": effort,
            "disableMcp": true
        });
        // Cancellation itself shipped before the upstream interruption flag.
        if interrupt_on_cancel {
            params["interruptOnCancel"] = true.into();
        }
        Some(Self {
            request_id,
            reply,
            deadline: Instant::now() + Duration::from_secs(12),
            pending_params: Some(params),
            turn_id,
        })
    }

    pub async fn response(
        mut self,
        wire: &mut Wire,
        account: &Account,
        frame: &Value,
    ) -> Option<Self> {
        if frame.get("error").is_some()
            || self.reply.is_canceled()
            || Instant::now() >= self.deadline
        {
            return None;
        }
        let result = &frame["result"];
        if let Some(params) = self.pending_params.take() {
            if !wire.can_probe()
                || !parse_account(result, wire.instance_id())
                    .ok()?
                    .identity_matches(account)
            {
                return None;
            }
            self.request_id = wire.control("thread/sample", params).await.ok()?;
            return Some(self);
        }
        if result["sourceTurnId"] == self.turn_id {
            let text = result["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty() && text.len() <= 8192)
                .map(str::to_owned);
            let usage = sample_usage(result);
            if self.reply.send(PromptSample { text, usage }).is_err() {
                log::trace!("Codex prediction owner was released");
            }
        }
        None
    }

    pub async fn cancel(self, wire: &mut Wire) {
        if self.pending_params.is_none()
            && wire
                .control(
                    "thread/sample/cancel",
                    json!({"requestId": self.request_id}),
                )
                .await
                .is_err()
        {
            log::trace!("Codex sample cancellation unavailable");
        }
    }
}

fn sample_usage(result: &Value) -> Option<language_model::TokenUsage> {
    let input = result["inputTokens"].as_u64()?;
    let output_tokens = result["outputTokens"].as_u64()?;
    input.checked_add(output_tokens)?;
    let cached = result["cachedInputTokens"].as_u64().unwrap_or_default();
    Some(language_model::TokenUsage {
        input_tokens: input.checked_sub(cached)?,
        output_tokens,
        cache_read_input_tokens: cached,
        ..Default::default()
    })
}

pub(super) async fn for_each_page(
    wire: &mut Wire,
    method: &'static str,
    mut params: Value,
    mut receive: impl FnMut(Vec<Value>) -> Result<()>,
) -> Result<()> {
    let mut count = 0;
    let mut seen = HashSet::default();
    loop {
        let mut page = wire.call(method, params.clone()).await?;
        let Value::Array(items) = page["data"].take() else {
            bail!("Invalid native {method} response")
        };
        count += items.len();
        ensure!(count <= 100_000, "Native history exceeds the replay limit");
        receive(items)?;
        let Some(cursor) = page["nextCursor"].as_str() else {
            break;
        };
        ensure!(
            seen.insert(cursor.to_owned()) && seen.len() < 1024,
            "Invalid native pagination"
        );
        params["cursor"] = cursor.into();
    }
    Ok(())
}

pub(super) use super::catalog::{RateLimits, model};

pub(super) fn verify_thread(thread: &Value, id: Option<&str>, cwd: &Path) -> Result<String> {
    let actual = string(thread, "id")?;
    ensure!(
        id.is_none_or(|id| id == actual)
            && thread["modelProvider"] == "openai"
            && Path::new(&string(thread, "cwd")?) == cwd,
        "Codex returned a different project, thread or model provider"
    );
    Ok(actual)
}

pub(super) async fn open(
    wire: &mut Wire,
    cwd: &Path,
    original: Option<String>,
    fork: bool,
    version: &str,
) -> Result<(Account, SessionInfo, Projection)> {
    let version = initialize(wire, version).await?;
    let account = account(wire).await?;
    let mut models = Vec::new();
    for_each_page(
        wire,
        "model/list",
        json!({"modelProvider":"openai","limit":100}),
        |page| {
            models.extend(page.into_iter().filter_map(model));
            Ok(())
        },
    )
    .await?;
    let mut commands = commands_from_skills(&Value::Null, cwd)?;
    let skills = wire.call("skills/list", json!({"cwds":[cwd]})).await;
    let supports_skills = match skills {
        Ok(catalog) => {
            commands = commands_from_skills(&catalog, cwd)?;
            true
        }
        Err(error) if error.is::<super::wire::Rejection>() => false,
        Err(error) => return Err(error),
    };
    let modern = at_least(&version, 179);
    let experimental = wire.experimental && modern;
    let mut params = json!({
        "cwd":cwd,"modelProvider":"openai","sandbox":"read-only",
        "approvalPolicy":"on-request","approvalsReviewer":"user"
    });
    let mut saved_model = None;
    let mut saved_effort = None;
    let method = if let Some(original) = &original {
        super::operations::verify_owner(wire, original, cwd, &account).await?;
        if modern {
            params["excludeTurns"] = json!(true);
        }
        let previous = wire
            .call(
                "thread/read",
                json!({"threadId":original,"includeTurns":false}),
            )
            .await?;
        verify_thread(&previous["thread"], Some(original), cwd)?;
        // Supplying modelProvider also overrides the server's persisted model
        // selection. Keep the provider pinned and restore just these two fields.
        saved_model = previous["thread"]["model"].as_str().map(str::to_owned);
        saved_effort = previous["thread"]["reasoningEffort"]
            .as_str()
            .map(str::to_owned);
        if let Some(model) = models
            .iter()
            .find(|entry| Some(&entry.id) == saved_model.as_ref())
        {
            params["model"] = json!(model.id);
            if let Some(effort) = saved_effort
                .as_ref()
                .filter(|effort| model.efforts.contains(effort))
            {
                params["config"] = json!({"model_reasoning_effort": effort});
            }
        }
        params["threadId"] = original.clone().into();
        if fork { "thread/fork" } else { "thread/resume" }
    } else {
        if experimental {
            params["dynamicTools"] = json!([
                super::ide::definition(),
                crate::code::definition(),
                crate::resources::definition()
            ]);
            params["historyMode"] = json!("paginated");
        }
        "thread/start"
    };
    let response = wire.call(method, params).await?;
    let thread = &response["thread"];
    let session_id = verify_thread(thread, original.as_deref().filter(|_| !fork), cwd)?;
    ensure!(
        response["modelProvider"] == "openai"
            && Path::new(&string(&response, "cwd")?) == cwd
            && response["approvalPolicy"] == "on-request"
            && response["sandbox"]["type"] == "readOnly"
            && response["sandbox"]["networkAccess"] == false
            && response["approvalsReviewer"] == "user",
        "Unexpected Codex permission or provider settings"
    );
    let mut history = Vec::new();
    let mut projection = Projection::new(
        wire.instance_id(),
        cwd,
        &session_id,
        thread["parentThreadId"]
            .as_str()
            .or_else(|| thread["forkedFromId"].as_str())
            .map(str::to_owned),
    );
    if original.is_some() {
        let turns = thread["turns"].as_array();
        if modern
            || !response["turnsBackwardsCursor"].is_null()
            || !response["itemsBackwardsCursor"].is_null()
            || turns.is_some_and(|turns| {
                turns.iter().any(|turn| {
                    turn["itemsView"]
                        .as_str()
                        .is_some_and(|view| view != "full")
                })
            })
        {
            replay_pages(wire, &session_id, &mut projection, &mut history).await?;
        } else {
            for turn in turns.context("Missing Codex thread history")? {
                projection.replay(turn, &mut history)?;
            }
        }
    }
    let mut capabilities = [
        "approval",
        "questions",
        "sandbox",
        "steer",
        "interrupt",
        "resume",
        "fork",
        "subagents",
        "mcp",
        "terminal",
        "files",
        "compaction",
        "usage",
        "extensions",
    ]
    .map(str::to_owned)
    .to_vec();
    if account.is_chatgpt() {
        capabilities.push("rate-limits".into());
    }
    if modern {
        capabilities.push("session-operations".into());
        if account.is_chatgpt() {
            capabilities.push("account-history".into());
        }
    }
    if experimental {
        capabilities.extend(["ide-read", "plan-mode"].map(str::to_owned));
    }
    if supports_skills {
        capabilities.push("skills".into());
    }
    if wire.experimental && supports_sample(&version) {
        capabilities.push("thread/sample".into());
    }
    if !models.is_empty() {
        capabilities.push("model".into());
    }
    let model = string(&response, "model")?;
    let effort = response["reasoningEffort"]
        .as_str()
        .filter(|effort| {
            models
                .iter()
                .any(|entry| entry.id == model && entry.efforts.iter().any(|value| value == effort))
        })
        .map(str::to_owned);
    if saved_model.is_some_and(|saved| model != saved)
        || saved_effort.is_some_and(|saved| effort.as_ref() != Some(&saved))
    {
        history.push(Event::Extension {
            title: ui::t("Codex could not restore the saved model or reasoning effort. Check the current selection before sending.").to_owned(),
        });
    }
    if original.is_some() {
        ensure!(
            super::auth::account(wire).await?.identity_matches(&account),
            "Codex account changed during history load"
        );
    }
    let service_tier = response
        .get("serviceTier")
        .map(|tier| tier.as_str().map(str::to_owned));
    let permissions = super::permissions::load(wire, cwd, &session_id).await?;
    let info = SessionInfo {
        claude: None,
        open_code: None,
        permissions,
        service_tier,
        commands,
        session_id,
        version,
        capabilities,
        models,
        model: Some(model),
        effort,
        plan: account.plan.clone(),
        history,
    };
    projection.core.update(|state| {
        state.read_only_verified = true;
        state.runtime_version = info.version.clone();
        state.capabilities = info.capabilities.clone();
        state.connection = crate::session::ConnectionState::Ready;
    });
    Ok((account, info, projection))
}

pub(super) fn attach_skill(content: &mut Vec<Value>, commands: &[NativeCommand]) {
    let Some(first) = content.first_mut() else {
        return;
    };
    let Some(text) = first["text"]
        .as_str()
        .and_then(|text| text.strip_prefix('/'))
    else {
        return;
    };
    if text.trim() == "review" || text.trim() == "compact" || text.starts_with("plan ") {
        return;
    }
    let Some(name) = text.split_whitespace().next() else {
        return;
    };
    let Some(skill) = commands.iter().find(|command| command.name == name) else {
        return;
    };
    if let Some(path) = &skill.codex_skill_path {
        first["text"] = format!("${text}").into();
        content.push(json!({"type":"skill","name":skill.name,"path":path}));
    }
}

pub(super) fn turn_params(thread: &str, input: Value, steer: Option<&str>) -> Result<Value> {
    let content = input["content"]
        .as_array()
        .context("Missing native input")?
        .iter()
        .map(|block| {
            if block["type"] == "skill" {
                return Ok(block.clone());
            }
            if block["type"] == "image" {
                let url = format!(
                    "data:{};base64,{}",
                    string(block, "mimeType")?,
                    string(block, "data")?
                );
                Ok(json!({"type":"image","url":url}))
            } else {
                Ok(json!({"type":"text","text":block["text"],"text_elements":[]}))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(turn) = steer {
        return Ok(json!({"threadId":thread,"expectedTurnId":turn,"input":content}));
    }
    let mut params = json!({
        "threadId": thread, "input": content, "model": input["model"], "effort": input["effort"],

    });
    super::catalog::apply_speed(&input, &mut params)?;
    super::permissions::apply_turn(&input, &mut params)?;
    Ok(params)
}

#[derive(Default)]
pub(super) struct CompletionWatch {
    progress: Option<TurnProgress>,
    sync_hooks: HashSet<String>,
    probe: Option<Probe>,
    deadline: Option<Instant>,
    failed_reads: usize,
}

enum Probe {
    Thread(u64),
    LatestTurn(u64),
}

impl CompletionWatch {
    pub(super) fn exhausted(&self) -> bool {
        self.failed_reads >= 3
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    fn check_after(&mut self, delay: Duration) {
        if self.probe.is_none() {
            self.deadline = Some(Instant::now() + delay);
        }
    }

    pub(super) fn observe(&mut self, method: &str, params: &Value) -> Option<Option<TurnProgress>> {
        let previous = self.progress;
        match method {
            "thread/status/changed" => match params["status"]["type"].as_str() {
                // Idle normally precedes turn/completed by a few milliseconds.
                Some("idle" | "systemError") => self.check_after(Duration::from_millis(400)),
                Some("active") if self.progress.is_none() => self.reset(),
                _ => {}
            },
            "hook/started" if params["run"]["executionMode"] == "sync" => {
                if let Some(id) = params["run"]["id"].as_str() {
                    self.sync_hooks.insert(id.to_owned());
                }
            }
            "hook/completed" => {
                if let Some(id) = params["run"]["id"].as_str() {
                    self.sync_hooks.remove(id);
                }
            }
            "item/completed"
                if params["item"]["type"] == "agentMessage"
                    && params["item"]["phase"] == "final_answer" =>
            {
                self.progress = Some(TurnProgress::Finalizing);
                self.check_after(Duration::from_secs(2));
            }
            "item/started"
            | "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
            | "turn/steer" => self.reset(),
            "error" => {
                if params["willRetry"] == true {
                    self.progress = Some(TurnProgress::Reconnecting);
                }
                self.check_after(Duration::from_secs(2));
            }
            _ => {}
        }
        if self.progress == Some(TurnProgress::Finalizing) && !self.sync_hooks.is_empty() {
            self.progress = Some(TurnProgress::RunningHook);
        } else if self.progress == Some(TurnProgress::RunningHook) && self.sync_hooks.is_empty() {
            self.progress = Some(TurnProgress::Finalizing);
        }
        (self.progress != previous).then_some(self.progress)
    }

    fn reset(&mut self) {
        self.progress = None;
        self.deadline = None;
        // Wire still owns the old control ID and will consume its late reply.
        self.probe = None;
        self.failed_reads = 0;
    }

    fn retry(&mut self) {
        self.failed_reads += 1;
        if self.failed_reads < 3 {
            self.check_after(Duration::from_secs(2));
        } else {
            log::warn!("Could not confirm Codex status. Waiting for the native turn result.");
        }
    }

    pub(super) async fn poll(&mut self, wire: &mut Wire, thread: &str) -> Result<()> {
        self.deadline = None;
        if self.probe.take().is_some() || !wire.can_probe() {
            // Status reads are advisory. In particular, a long Stop hook must
            // not be killed just because a read went unanswered.
            self.retry();
            return Ok(());
        }
        let request = wire
            .control(
                "thread/read",
                json!({"threadId":thread,"includeTurns":false}),
            )
            .await?;
        self.probe = Some(Probe::Thread(request));
        self.deadline = Some(Instant::now() + Duration::from_secs(15));
        Ok(())
    }

    // Read metadata only. An answer, token count or thread-wide idle signal
    // cannot distinguish a finished turn from an interruption or follow-up.
    pub(super) async fn response(
        &mut self,
        wire: &mut Wire,
        id: u64,
        frame: &Value,
        thread: &str,
        turn: &str,
    ) -> Result<Option<Value>> {
        let Some(probe) = &self.probe else {
            return Ok(None);
        };
        let (Probe::Thread(expected) | Probe::LatestTurn(expected)) = probe;
        if id != *expected {
            return Ok(None);
        }
        let checking_thread = matches!(probe, Probe::Thread(_));
        self.probe = None;
        self.deadline = None;
        if frame.get("error").is_some() {
            // An older server can still deliver the original turn/completed.
            self.retry();
            return Ok(None);
        }
        let result = &frame["result"];
        if checking_thread {
            let info = &result["thread"];
            ensure!(
                info["id"] == thread,
                "Codex returned a different thread during recovery"
            );
            match info["status"]["type"].as_str() {
                Some("active") => {
                    self.failed_reads = 0;
                    if self.progress.is_some() {
                        self.check_after(Duration::from_secs(10));
                    }
                }
                Some("idle" | "systemError") => {
                    let request = wire.control("thread/turns/list", json!({
                        "threadId":thread,"sortDirection":"desc","limit":1,"itemsView":"notLoaded"
                    })).await?;
                    self.probe = Some(Probe::LatestTurn(request));
                    self.deadline = Some(Instant::now() + Duration::from_secs(15));
                }
                Some("notLoaded") => bail!("Codex unloaded the thread. Reopen it to resume."),
                _ => self.retry(),
            }
        } else {
            let latest = &result["data"][0];
            if latest["id"] == turn
                && latest["completedAt"].is_i64()
                && matches!(
                    latest["status"].as_str(),
                    Some("completed" | "failed" | "interrupted")
                )
            {
                return Ok(Some(latest.clone()));
            }
            // The history writer can trail the live thread. Never apply another
            // turn's result to this prompt, even when that turn is now idle.
            self.retry();
        }
        Ok(None)
    }
}

pub(super) use super::events::Projection;

pub(super) fn commands_from_skills(catalog: &Value, cwd: &Path) -> Result<Vec<NativeCommand>> {
    let mut commands = vec![NativeCommand {
        name: "compact".into(),
        description: ui::t("Context compaction").to_owned(),
        codex_skill_path: None,
    }];
    for entry in catalog["data"].as_array().into_iter().flatten() {
        if entry["cwd"].as_str().map(Path::new) != Some(cwd) {
            continue;
        }
        for skill in entry["skills"].as_array().into_iter().flatten() {
            if skill["enabled"] == true && skill["name"] != "compact" {
                commands.push(NativeCommand {
                    name: string(skill, "name")?,
                    description: skill["description"].as_str().unwrap_or_default().to_owned(),
                    codex_skill_path: Some(string(skill, "path")?),
                });
            }
        }
    }

    Ok(commands)
}

async fn replay_pages(
    wire: &mut Wire,
    session: &str,
    projection: &mut Projection,
    history: &mut Vec<Event>,
) -> Result<()> {
    let mut params =
        json!({"threadId":session,"sortDirection":"asc","itemsView":"full","limit":32});
    let mut seen = HashSet::default();
    loop {
        let response = wire.call("thread/turns/list", params.clone()).await?;
        for source in response["data"]
            .as_array()
            .context("Missing Codex turn page")?
        {
            if source["itemsView"]
                .as_str()
                .is_some_and(|view| view != "full")
                || !source["items"].is_array()
            {
                let id = string(source, "id")?;
                let mut turn = source.clone();
                let mut items = Vec::new();
                for_each_page(
                    wire,
                    "thread/items/list",
                    json!({"threadId":session,"turnId":id,"sortDirection":"asc","limit":128}),
                    |page| {
                        for mut entry in page {
                            ensure!(
                                entry["turnId"] == id && entry["outputDeferred"] != true,
                                "Incomplete or foreign history item"
                            );
                            items.push(entry["item"].take());
                        }
                        Ok(())
                    },
                )
                .await?;
                turn["items"] = Value::Array(items);
                projection.replay(&turn, history)?;
            } else {
                projection.replay(source, history)?;
            }
        }
        let Some(cursor) = response["nextCursor"].as_str() else {
            break;
        };
        ensure!(
            seen.insert(cursor.to_owned()) && seen.len() < 1024,
            "Invalid turn pagination"
        );
        params["cursor"] = cursor.into();
    }
    Ok(())
}
