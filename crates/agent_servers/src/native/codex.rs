use super::{
    domain::{Event, Model, NativeCommand, SessionInfo},
    wire::Wire,
};
use acp_thread::{PromptSample, TurnProgress};
use anyhow::{Context as _, Result, bail, ensure};
use collections::{HashMap, HashSet};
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
    handshake(wire, version, true).await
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
    let agent = string(&result, "userAgent")?;
    Ok(agent
        .split_whitespace()
        .next()
        .and_then(|value| value.split_once('/'))
        .map_or("unknown", |(_, version)| version)
        .to_owned())
}

pub(super) fn login_details(result: &Value) -> Result<(String, String)> {
    ensure!(
        result["type"] == "chatgpt",
        "Unexpected Codex authentication method"
    );
    let text = string(result, "authUrl")?;
    let url =
        http_client::Url::parse(&text).map_err(|_| anyhow::anyhow!("Invalid Codex login URL"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("auth.openai.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Unexpected Codex login origin"
    );
    Ok((string(result, "loginId")?, text))
}

#[derive(PartialEq)]
pub(super) struct Account {
    identity: String,
    pub(super) plan: Option<String>,
}

pub(super) async fn account(wire: &mut Wire) -> Result<Account> {
    let result = wire
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    parse_account(&result)
}

fn parse_account(result: &Value) -> Result<Account> {
    let account = &result["account"];
    if account["type"] != "chatgpt" {
        return Err(acp_thread::AuthRequired::new()
            .with_description(
                ui::t("Use Codex with ChatGPT. API keys and Luma model credentials are separate.")
                    .to_owned(),
            )
            .into());
    }
    Ok(Account {
        identity: result["userId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .or_else(|| account["email"].as_str().filter(|email| !email.is_empty()))
            .context("Codex did not identify the signed-in ChatGPT account")?
            .to_owned(),
        plan: account["planType"].as_str().map(str::to_owned),
    })
}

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
            if !wire.can_probe() || !parse_account(result).ok()?.identity_matches(account) {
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

async fn for_each_page(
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

pub(super) fn model(item: Value) -> Option<Model> {
    if item["hidden"] == true {
        return None;
    }
    let id = item["model"]
        .as_str()
        .or_else(|| item["id"].as_str())?
        .to_owned();
    Some(Model {
        name: item["displayName"].as_str().unwrap_or(&id).to_owned(),
        default_effort: item["defaultReasoningEffort"].as_str().map(str::to_owned),
        efforts: item["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| option["reasoningEffort"].as_str().map(str::to_owned))
            .collect(),
        fast: item["additionalSpeedTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|value| value == "fast")
            || item["serviceTiers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|value| value["id"] == "fast" || value["id"] == "priority"),
        image: Some(
            item["inputModalities"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|value| value == "image"),
        ),
        id,
    })
}

fn verify_thread(thread: &Value, id: Option<&str>, cwd: &Path) -> Result<String> {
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
) -> Result<(Account, SessionInfo)> {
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
    let mut commands = vec![NativeCommand {
        name: "compact".into(),
        description: ui::t("Context compaction").to_owned(),
        codex_skill_path: None,
    }];
    let skills = wire.call("skills/list", json!({"cwds":[cwd]})).await;
    let supports_skills = match skills {
        Ok(catalog) => {
            for entry in catalog["data"].as_array().into_iter().flatten() {
                if entry["cwd"].as_str().map(Path::new) != Some(cwd) {
                    continue;
                }
                for skill in entry["skills"].as_array().into_iter().flatten() {
                    if skill["enabled"] == true && skill["name"] != "compact" {
                        commands.push(NativeCommand {
                            name: string(skill, "name")?,
                            description: skill["description"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            codex_skill_path: Some(string(skill, "path")?),
                        });
                    }
                }
            }
            true
        }
        Err(error) if error.is::<super::wire::Rejection>() => false,
        Err(error) => return Err(error),
    };
    let mut params = json!({
        "cwd":cwd,"modelProvider":"openai","sandbox":"read-only",
        "approvalPolicy":"on-request","approvalsReviewer":"user"
    });
    let mut saved_model = None;
    let mut saved_effort = None;
    let method = if let Some(original) = &original {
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
    if original.is_some() {
        // Release each page after projection. In particular, do not build a
        // second complete copy of long conversations with image attachments.
        let mut budget = super::media::Budget::default();
        let mut project_turns = |turns: &[Value]| -> Result<()> {
            for turn in turns {
                ensure!(
                    turn["status"] != "inProgress",
                    "Codex thread is still active"
                );
                let mut projection = Projection {
                    media: std::mem::take(&mut budget),
                    ..Default::default()
                };
                for item in turn["items"]
                    .as_array()
                    .context("Missing Codex turn items")?
                {
                    if let Some(event) = projection.item(item, true, true)? {
                        ensure!(
                            history.len() < 100_000,
                            "Native history exceeds the replay limit"
                        );
                        history.push(event);
                    }
                }
                budget = projection.media;
            }
            Ok(())
        };
        if !response["turnsBackwardsCursor"].is_null()
            || !response["itemsBackwardsCursor"].is_null()
            || thread["turns"].as_array().is_some_and(|turns| {
                turns.iter().any(|turn| {
                    turn["itemsView"]
                        .as_str()
                        .is_some_and(|view| view != "full")
                })
            })
        {
            for_each_page(
                wire,
                "thread/turns/list",
                json!({"threadId":session_id,"sortDirection":"asc","itemsView":"full","limit":32}),
                |page| project_turns(&page),
            )
            .await?;
        } else {
            project_turns(
                thread["turns"]
                    .as_array()
                    .context("Missing Codex thread history")?,
            )?;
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
    if supports_skills {
        capabilities.push("skills".into());
    }
    if supports_sample(&version) {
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
    let fast = matches!(response["serviceTier"].as_str(), Some("fast" | "priority"))
        && models.iter().any(|entry| entry.id == model && entry.fast);
    let permissions = super::permissions::load(wire, cwd, &session_id).await?;
    let info = SessionInfo {
        permissions,
        fast,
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
    Ok((account, info))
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
        "serviceTier": if input["fast"] == true { Some("fast") } else { None },
    });
    super::permissions::apply_turn(&input, &mut params)?;
    Ok(params)
}

#[derive(Default)]
pub(super) struct RateLimits {
    windows: [Option<language_model::QuotaWindow>; 2],
}

impl RateLimits {
    pub(super) fn exhausted(&self) -> bool {
        self.windows.iter().flatten().any(|window| {
            window.used_percent >= 100.0
                && window
                    .resets_at
                    .is_none_or(|reset| reset > chrono::Utc::now().timestamp())
        })
    }

    // Rolling notifications can omit one window or describe a different
    // metered product. Keep only Codex's numeric counters for this process.
    pub(super) fn update(&mut self, value: &Value) -> Option<Vec<language_model::QuotaWindow>> {
        if !value["limitId"].is_null() && value["limitId"] != "codex" {
            return None;
        }
        let mut changed = false;
        for (window, key) in self.windows.iter_mut().zip(["primary", "secondary"]) {
            let source = &value[key];
            let Some(used_percent) = source["usedPercent"]
                .as_f64()
                .filter(|percent| (0.0..=100.).contains(percent))
            else {
                continue;
            };
            let next = language_model::QuotaWindow {
                name: None,
                used_percent,
                duration_seconds: source["windowDurationMins"]
                    .as_u64()
                    .filter(|duration| *duration > 0)
                    .and_then(|minutes| minutes.checked_mul(60)),
                resets_at: source["resetsAt"].as_i64().filter(|seconds| *seconds > 0),
            };
            if window.as_ref() != Some(&next) {
                *window = Some(next);
                changed = true;
            }
        }
        changed.then(|| self.windows.iter().flatten().cloned().collect())
    }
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

#[derive(Default)]
pub(super) struct Projection {
    pub media: super::media::Budget,
    text: HashMap<String, String>,
    output: HashMap<String, String>,
    finished: HashSet<String>,
    pub patches: HashMap<String, String>,
}

impl Projection {
    pub fn already_finished(&self, params: &Value) -> bool {
        params["itemId"]
            .as_str()
            .or_else(|| params["item"]["id"].as_str())
            .is_some_and(|id| self.finished.contains(id))
    }

    pub fn notification(&mut self, method: &str, params: &Value) -> Result<Option<Event>> {
        Ok(match method {
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/plan/delta" => {
                let id = string(params, "itemId")?;
                if self.finished.contains(&id) {
                    return Ok(None);
                }
                let text = params["delta"]
                    .as_str()
                    .context("Missing Codex text delta")?
                    .to_owned();
                self.text.entry(id.clone()).or_default().push_str(&text);
                Some(if method == "item/agentMessage/delta" {
                    Event::Text { text, id: Some(id) }
                } else {
                    Event::Thought { text, id: Some(id) }
                })
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let id = string(params, "itemId")?;
                let delta = params["delta"].as_str().context("Missing output delta")?;
                if self.finished.contains(&id) {
                    return Ok(None);
                }
                let output = self.output.entry(id.clone()).or_default();
                if output.len() < 1024 * 1024 {
                    output.push_str(delta);
                }
                Some(Event::ToolDelta {
                    id,
                    text: delta.to_owned(),
                })
            }
            "item/fileChange/patchUpdated" => self.item(
                &json!({"id":params["itemId"],"type":"fileChange","changes":params["changes"]}),
                false,
                false,
            )?,
            "item/started" | "item/completed" => {
                self.item(&params["item"], method == "item/completed", false)?
            }
            "thread/tokenUsage/updated" if !params["tokenUsage"].is_null() => {
                let usage = &params["tokenUsage"];
                let last = &usage["last"];
                Some(Event::Usage {
                    used: last["totalTokens"]
                        .as_u64()
                        .context("Missing token usage")?,
                    total: usage["modelContextWindow"].as_u64(),
                    input: last["inputTokens"].as_u64(),
                    output: last["outputTokens"].as_u64(),
                })
            }
            "turn/plan/updated" => {
                let steps = params["plan"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|step| {
                        Some((
                            step["step"].as_str()?.to_owned(),
                            step["status"].as_str()?.to_owned(),
                        ))
                    })
                    .collect();
                Some(Event::TurnPlan { steps })
            }
            "model/rerouted" => Some(Event::Extension {
                title: format!("Codex · {}", string(params, "toModel")?),
            }),
            _ => None,
        })
    }

    fn item(&mut self, item: &Value, done: bool, replay: bool) -> Result<Option<Event>> {
        let id = string(item, "id")?;
        let kind = string(item, "type")?;
        if self.finished.contains(&id) {
            return Ok(None);
        }
        if done {
            self.finished.insert(id.clone());
        }
        let mut output = self.output.remove(&id);
        let mut media = super::media::Blocks::default();
        let mut path = None;
        let mut additional_paths = Vec::new();
        let (title, tool_kind) = match kind.as_str() {
            "userMessage" if replay => {
                let blocks = item["content"].as_array().context("Missing user content")?;
                if blocks.iter().any(|block| {
                    !matches!(block["type"].as_str(), Some("text" | "skill" | "mention"))
                }) {
                    return Ok(Some(Event::Message {
                        id,
                        user: true,
                        content: self.media.blocks(blocks),
                    }));
                }
                let text = blocks
                    .iter()
                    .filter_map(|block| match block["type"].as_str()? {
                        "text" => block["text"].as_str(),
                        "skill" | "mention" => block["name"].as_str(),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(Some(Event::User { text, id: Some(id) }));
            }
            "userMessage" => return Ok(None),
            "agentMessage" | "plan" | "reasoning" => {
                if !done {
                    return Ok(None);
                }
                let text = if kind == "reasoning" {
                    item["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    item["text"].as_str().unwrap_or_default().to_owned()
                };
                let text = match self.text.remove(&id) {
                    Some(prefix)
                        if !text.starts_with(&prefix)
                            && (!text.is_empty() || kind == "agentMessage") =>
                    {
                        return Ok(Some(Event::Snapshot {
                            id,
                            text,
                            thought: kind != "agentMessage",
                        }));
                    }
                    Some(prefix) => text.strip_prefix(&prefix).unwrap_or_default().to_owned(),
                    None => text,
                };
                if text.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(if kind == "agentMessage" {
                    Event::Text { text, id: Some(id) }
                } else {
                    Event::Thought { text, id: Some(id) }
                }));
            }
            "contextCompaction" => {
                return Ok(done.then(|| Event::Compaction {
                    text: String::new(),
                }));
            }
            "commandExecution" => {
                output = item["aggregatedOutput"]
                    .as_str()
                    .map(str::to_owned)
                    .or(output);
                let command = string(item, "command")?;
                // A single declared read is unambiguous. A pipeline with even one
                // unknown action must keep the original executable command visible.
                let read = matches!(item["commandActions"].as_array().map(Vec::as_slice),
                    Some([action]) if action["type"] == "read" && action["command"] == command
                        && action["path"].as_str().is_some_and(|path| !path.is_empty()));
                (command, if read { "read" } else { "execute" })
            }
            "fileChange" => {
                let changes = item["changes"].as_array().context("Missing file changes")?;
                self.patches.remove(&id);
                if !changes.is_empty() {
                    let details = changes
                        .iter()
                        .map(|change| {
                            let target = string(change, "path")?;
                            let diff = change["diff"].as_str().context("Invalid file change")?;
                            ensure!(
                                !target.trim().is_empty() && !target.contains(char::is_control),
                                "Invalid file change path"
                            );
                            Ok(format!("{target}\n{diff}"))
                        })
                        .collect::<Result<Vec<_>>>()?
                        .join("\n");
                    path = changes
                        .first()
                        .and_then(|change| change["path"].as_str())
                        .map(str::to_owned);
                    additional_paths.extend(
                        changes
                            .iter()
                            .skip(1)
                            .filter_map(|change| change["path"].as_str().map(str::to_owned)),
                    );
                    if !done {
                        self.patches.insert(id.clone(), details.clone());
                    }
                    output = Some(details);
                }
                (
                    path.clone()
                        .filter(|_| additional_paths.is_empty())
                        .unwrap_or_else(|| ui::t("File changes").to_owned()),
                    "edit",
                )
            }
            // This records an inspection performed by Codex. Its path is not
            // an attachment or permission to read the file during replay.
            "imageView" => (ui::t("Inspect image").to_owned(), "read"),
            "imageGeneration" if done && item["status"] == "completed" => {
                return Ok(Some(Event::Message {
                    id,
                    user: false,
                    content: self.media.blocks(std::slice::from_ref(item)),
                }));
            }
            "imageGeneration" if !done => return Ok(None),
            "imageGeneration" => {
                return Ok(Some(Event::Extension {
                    title: ui::t("Image generation failed.").to_owned(),
                }));
            }
            "mcpToolCall" => {
                if let Some(items) = item["result"]["content"].as_array()
                    && items.iter().any(|block| block["type"] == "image")
                {
                    media = self.media.blocks(items);
                } else {
                    output = item
                        .get("result")
                        .filter(|value| !value.is_null())
                        .map(Value::to_string);
                }
                (
                    format!("{} · {}", string(item, "server")?, string(item, "tool")?),
                    "other",
                )
            }
            "collabAgentToolCall" => {
                output = item.get("agentsStates").map(Value::to_string);
                (
                    format!("{} · {}", ui::t("Subagents"), string(item, "tool")?),
                    "other",
                )
            }
            "subAgentActivity" => (
                format!(
                    "{} · {}",
                    ui::t("Subagents"),
                    item["agentPath"].as_str().unwrap_or_default()
                ),
                "other",
            ),
            "dynamicToolCall" => {
                if let Some(items) = item["contentItems"].as_array() {
                    media = self.media.blocks(items);
                }
                (string(item, "tool")?, "other")
            }
            "webSearch" => (
                item["query"].as_str().unwrap_or("Web search").to_owned(),
                "search",
            ),
            _ => return Ok(done.then_some(Event::Extension { title: kind })),
        };
        let status = if !done {
            "running"
        } else if matches!(
            item["status"].as_str(),
            Some("failed" | "declined" | "interrupted" | "cancelled" | "canceled")
        ) || item["success"] == false
            || item["exitCode"].as_i64().is_some_and(|code| code != 0)
        {
            "failed"
        } else {
            "completed"
        };
        Ok(Some(Event::Tool {
            id,
            title,
            kind: tool_kind.to_owned(),
            status: status.to_owned(),
            output,
            path,
            additional_paths,
            media,
        }))
    }
}

impl Account {
    pub fn identity_matches(&self, previous: &Self) -> bool {
        self.identity == previous.identity
    }
}
