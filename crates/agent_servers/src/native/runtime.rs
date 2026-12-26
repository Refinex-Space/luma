pub(super) use super::interaction::Question;
use super::{
    NativeProvider,
    codex::{self, string},
    domain::{Event, Input, SessionInfo},
    interaction::{Pending, Response, question},
    launch::Launch,
    wire::Wire,
};
use acp_thread::{AcpThread, ClientUserMessageId};
use agent_client_protocol::{v1::schema as v1, v2::schema as acp};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use collections::HashMap;
use futures::channel::oneshot;
use gpui::{App, Task, WeakEntity};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use util::ResultExt as _;

type Completion = oneshot::Sender<Result<v1::StopReason>>;

pub(super) enum Command {
    Sample {
        prompt: String,
        effort: String,
        reply: oneshot::Sender<acp_thread::PromptSample>,
    },
    DisableSuggestions,
    Prompt {
        input: Input,
        reply: Completion,
    },
    Steer {
        input: Input,
        content: Vec<acp::ContentBlock>,
        reply: Completion,
    },
    Interrupt,
    Answer {
        ticket: u64,
        answer: Value,
    },
}

pub(super) enum Update {
    Suggestion(String),
    Event(Event),
    Ask(u64, Question),
    Withdraw(u64),
    Progress(Option<acp_thread::TurnProgress>),
    Plan(Option<String>),
    Quota(language_model::AccountQuota),
    Settled(Completion, Result<v1::StopReason>),
    Steered(Completion, Vec<acp::ContentBlock>),
    Rejected(Completion, anyhow::Error),
}

struct Steering {
    id: u64,
    content: Vec<acp::ContentBlock>,
    reply: Completion,
    deadline: Instant,
}

struct Turn {
    id: String,
    prediction_eligible: bool,
    reply: Completion,
    projection: codex::Projection,
    completion: codex::CompletionWatch,
    stopping: Option<(u64, Instant)>,
    steering: Option<Steering>,
}

pub(super) struct Driver {
    wire: Wire,
    account: Option<codex::Account>,
    limits: codex::RateLimits,
    session: String,
    turn: Option<Turn>,
    completed_turn: Option<String>,
    can_sample: bool,
    interrupt_sample_on_cancel: bool,
    claude_suggestions: bool,
    sample: Option<codex::Sample>,
    next_ticket: u64,
    pending: HashMap<u64, (Value, Response)>,
    pub journal: super::domain::Journal,
}

impl Driver {
    pub async fn open(
        provider: NativeProvider,
        launch: Launch,
        original: Option<String>,
        fork: bool,
        version: String,
        prompt_suggestions: bool,
    ) -> Result<(Self, SessionInfo)> {
        let cwd = launch.cwd.clone();
        let executable = launch.executable.clone();
        let mut wire = Wire::spawn(launch)?;
        let (account, info) = if provider == NativeProvider::Codex {
            let (account, info) = codex::open(&mut wire, &cwd, original, fork, &version).await?;
            (Some(account), info)
        } else {
            let mut params =
                json!({"cwd":cwd,"sessionId":original,"fork":fork,"executable":executable});
            if provider == NativeProvider::Claude {
                params["promptSuggestions"] = prompt_suggestions.into();
            }
            let result = wire.call("open", params).await.with_context(|| match provider {
                NativeProvider::Claude => "Claude Agent SDK initialization failed. Check the API key and SDK installation.",
                _ => "OpenCode initialization failed. Check OpenCode 2, Node 22+ and the project's provider configuration.",
            })?;
            let mut info: SessionInfo = serde_json::from_value(result)
                .map_err(|_| anyhow!("Invalid SDK session metadata"))?;
            let mut budget = super::media::Budget::default();
            for mut frame in wire.queued() {
                ensure!(
                    frame["method"] == "history",
                    "Unexpected frame during SDK replay"
                );
                info.history
                    .push(sdk_event(frame["params"].take(), &mut budget)?);
            }
            (None, info)
        };
        let journal = super::domain::Journal::new(provider, info.session_id.clone());
        Ok((
            Self {
                wire,
                account,
                limits: Default::default(),
                session: info.session_id.clone(),
                turn: None,
                completed_turn: None,
                interrupt_sample_on_cancel: codex::at_least(&info.version, 167),
                can_sample: provider == NativeProvider::Codex
                    && info
                        .capabilities
                        .iter()
                        .any(|capability| capability == "thread/sample"),
                claude_suggestions: provider == NativeProvider::Claude && prompt_suggestions,
                sample: None,
                next_ticket: 0,
                pending: HashMap::default(),
                journal,
            },
            info,
        ))
    }

    pub async fn run(
        mut self,
        commands: async_channel::Receiver<Command>,
        updates: async_channel::Sender<Update>,
        closing: impl Future<Output = ()>,
    ) -> Result<()> {
        let result = smol::future::or(
            async {
                closing.await;
                Ok(())
            },
            self.drive(&commands, &updates),
        )
        .await;
        if let Err(error) = &result
            && let Some(turn) = self.turn.take()
        {
            send(
                &updates,
                Update::Settled(turn.reply, Err(anyhow!("{error}"))),
            )
            .await
            .log_err();
        }
        commands.close();
        drop(updates);
        self.shutdown().await;
        result
    }

    pub async fn shutdown(self) {
        self.wire.shutdown().await;
    }

    async fn drive(
        &mut self,
        commands: &async_channel::Receiver<Command>,
        updates: &async_channel::Sender<Update>,
    ) -> Result<()> {
        enum Incoming {
            Frame(Result<Value>),
            Command(Option<Command>),
            CancelSample,
            Timeout,
        }
        loop {
            let control_deadline = self.turn.as_ref().and_then(|turn| {
                if let Some((_, deadline)) = turn.stopping {
                    Some(deadline)
                } else if self.pending.is_empty() {
                    turn.steering.as_ref().map(|steering| steering.deadline)
                } else {
                    None
                }
            });
            let probe_deadline = self
                .turn
                .as_ref()
                .and_then(|turn| turn.completion.deadline());
            let sample_deadline = self.sample.as_ref().map(|sample| sample.deadline);
            let deadline = control_deadline
                .into_iter()
                .chain(probe_deadline)
                .chain(sample_deadline)
                .min();
            let executor = self.wire.executor.clone();
            let incoming = smol::future::race(
                smol::future::or(
                    async {
                        if let Some(sample) = &mut self.sample {
                            sample.reply.cancellation().await;
                            Incoming::CancelSample
                        } else {
                            std::future::pending().await
                        }
                    },
                    async { Incoming::Frame(self.wire.next().await) },
                ),
                smol::future::or(
                    async { Incoming::Command(commands.recv().await.ok()) },
                    async {
                        match deadline {
                            Some(deadline) => {
                                executor
                                    .timer(deadline.saturating_duration_since(Instant::now()))
                                    .await;
                                Incoming::Timeout
                            }
                            None => std::future::pending().await,
                        }
                    },
                ),
            )
            .await;
            match incoming {
                Incoming::Frame(frame) => self.frame(frame?, updates).await?,
                Incoming::Command(Some(command)) => self.command(command, updates).await?,
                Incoming::Command(None) => return Ok(()),
                Incoming::CancelSample => self.cancel_sample().await,
                Incoming::Timeout if sample_deadline == deadline => self.cancel_sample().await,
                Incoming::Timeout if probe_deadline == deadline => {
                    if let Some(turn) = &mut self.turn {
                        turn.completion.poll(&mut self.wire, &self.session).await?;
                    }
                }
                Incoming::Timeout => bail!(
                    "Native control request timed out. Check the original session before retrying."
                ),
            }
        }
    }

    async fn cancel_sample(&mut self) {
        if let Some(sample) = self.sample.take() {
            sample.cancel(&mut self.wire).await;
        }
    }

    async fn command(
        &mut self,
        command: Command,
        updates: &async_channel::Sender<Update>,
    ) -> Result<()> {
        match command {
            Command::Sample {
                prompt,
                effort,
                reply,
            } => {
                if self.can_sample
                    && self.turn.is_none()
                    && self.sample.is_none()
                    && !self.limits.exhausted()
                    && let Some(turn) = self.completed_turn.take()
                {
                    self.sample = codex::Sample::start(
                        &mut self.wire,
                        &self.session,
                        turn,
                        prompt,
                        effort,
                        reply,
                        self.interrupt_sample_on_cancel,
                    )
                    .await;
                }
            }
            Command::DisableSuggestions => {
                if self.claude_suggestions {
                    self.completed_turn = None;
                    if let Some(turn) = &mut self.turn {
                        turn.prediction_eligible = false;
                    }
                    if self.wire.can_probe()
                        && self
                            .wire
                            .control("disableSuggestions", json!({}))
                            .await
                            .is_err()
                    {
                        log::trace!("Claude prediction setting update unavailable");
                    }
                }
            }
            Command::Prompt { input, reply } => {
                self.completed_turn = None;
                self.cancel_sample().await;
                if self.turn.is_some() {
                    return send(
                        updates,
                        Update::Rejected(reply, anyhow!("A native turn is already active")),
                    )
                    .await;
                }
                let prediction_eligible = input.plain_prompt
                    && (self.can_sample
                        || (self.claude_suggestions && input.prompt_suggestions == Some(true)));
                let result = self.start(input, updates).await;
                match result {
                    Ok(id) => {
                        self.turn = Some(Turn {
                            id,
                            prediction_eligible,
                            reply,
                            stopping: None,
                            steering: None,
                            projection: Default::default(),
                            completion: Default::default(),
                        })
                    }
                    Err(error) => {
                        // An explicit RPC refusal leaves the server connected. A timeout,
                        // identity change or malformed reply cannot be treated the same way.
                        if self.account.is_some()
                            && let Some(rejection) = error.downcast_ref::<super::wire::Rejection>()
                            && matches!(rejection.method, "turn/start" | "thread/compact/start")
                        {
                            let message = match rejection.method {
                                "thread/compact/start" => {
                                    ui::t("Codex declined to compact this thread.")
                                }
                                _ => ui::t(
                                    "Codex declined this request. Check the model, reasoning effort and permissions before retrying.",
                                ),
                            };
                            return send(
                                updates,
                                Update::Rejected(
                                    reply,
                                    anyhow!("{message} ({} {})", rejection.method, rejection.code),
                                ),
                            )
                            .await;
                        }
                        send(updates, Update::Settled(reply, Err(error))).await?;
                        bail!("Native turn could not start");
                    }
                }
            }
            Command::Steer {
                input,
                content,
                reply,
            } => {
                self.verify_account(updates).await?;
                let Some(turn) = self
                    .turn
                    .as_mut()
                    .filter(|turn| turn.stopping.is_none() && turn.steering.is_none())
                else {
                    return send(
                        updates,
                        Update::Rejected(reply, anyhow!("There is no active turn to steer")),
                    )
                    .await;
                };
                let mut params = serde_json::to_value(input)?;
                turn.prediction_eligible = false;
                if self.account.is_some() {
                    params = codex::turn_params(&self.session, params, Some(&turn.id))?;
                } else {
                    params["expectedTurnId"] = turn.id.clone().into();
                }
                let id = self.wire.control("turn/steer", params).await?;
                turn.steering = Some(Steering {
                    id,
                    reply,
                    content,
                    deadline: Instant::now() + Duration::from_secs(120),
                });
            }
            Command::Interrupt => {
                self.completed_turn = None;
                self.cancel_sample().await;
                let Some(turn) = self.turn.as_mut() else {
                    return Ok(());
                };
                if turn.stopping.is_some() {
                    return Ok(());
                }
                if let Some(steering) = turn.steering.take() {
                    send(
                        updates,
                        Update::Rejected(
                            steering.reply,
                            anyhow!("Interrupted before confirmation"),
                        ),
                    )
                    .await?;
                }
                let id = self
                    .wire
                    .control(
                        "turn/interrupt",
                        json!({"threadId":self.session,"turnId":turn.id}),
                    )
                    .await?;
                turn.stopping = Some((id, Instant::now() + Duration::from_secs(12)));
                for (ticket, _) in self.pending.drain() {
                    send(updates, Update::Withdraw(ticket)).await?;
                }
            }
            Command::Answer { ticket, answer } => {
                if let Some((id, response)) = self.pending.remove(&ticket) {
                    self.resume_steering_timeout();
                    self.wire
                        .write(json!({"id":id,"result":response.result(answer)}))
                        .await?;
                }
            }
        }
        Ok(())
    }

    fn resume_steering_timeout(&mut self) {
        if self.pending.is_empty()
            && let Some(steering) = self.turn.as_mut().and_then(|turn| turn.steering.as_mut())
        {
            steering.deadline = Instant::now() + Duration::from_secs(120);
        }
    }

    async fn control_response(
        &mut self,
        frame: Value,
        updates: &async_channel::Sender<Update>,
    ) -> Result<()> {
        let id = frame["id"]
            .as_u64()
            .context("Missing native control response ID")?;
        if self
            .sample
            .as_ref()
            .is_some_and(|sample| sample.request_id == id)
            && let Some(sample) = self.sample.take()
            && let Some(account) = &self.account
        {
            if frame["error"]["code"] == -32601 {
                self.can_sample = false;
            }
            self.sample = sample.response(&mut self.wire, account, &frame).await;
            return Ok(());
        }
        // An interrupt or the terminal notification may have retired this request.
        // Wire has already verified the id belongs to this instance.
        let Some(turn) = self.turn.as_mut() else {
            return Ok(());
        };
        if let Some(recovered) = turn
            .completion
            .response(&mut self.wire, id, &frame, &self.session, &turn.id)
            .await?
        {
            self.journal.record(Some(&turn.id), &json!({"method":"thread/turns/list", "recovered":true, "status":recovered["status"]}));
            return self.settle(&recovered, updates).await;
        }
        if turn.stopping.is_some_and(|(request, _)| request == id) {
            ensure!(
                frame.get("error").is_none() && frame["result"].is_object(),
                "Native interrupt failed"
            );
        } else if turn
            .steering
            .as_ref()
            .is_some_and(|steering| steering.id == id)
        {
            let steering = turn.steering.take().context("Missing steering request")?;
            if frame.get("error").is_some() {
                return send(
                    updates,
                    Update::Rejected(
                        steering.reply,
                        anyhow!("The runtime did not confirm the additional input"),
                    ),
                )
                .await;
            }
            ensure!(
                frame["result"]["turnId"] == turn.id,
                "Mismatched turn in steering receipt"
            );
            if let Some(progress) = turn.completion.observe("turn/steer", &Value::Null) {
                send(updates, Update::Progress(progress)).await?;
            }
            send(updates, Update::Steered(steering.reply, steering.content)).await?;
        }
        Ok(())
    }

    async fn verify_account(&mut self, updates: &async_channel::Sender<Update>) -> Result<()> {
        if let Some(current) = &self.account {
            let account = codex::account(&mut self.wire).await?;
            ensure!(
                account.identity_matches(current),
                "Codex account changed. Reopen the session."
            );
            if account.plan != current.plan {
                self.limits = Default::default();
                send(updates, Update::Plan(account.plan.clone())).await?;
            }
            self.account = Some(account);
        }
        Ok(())
    }

    async fn start(
        &mut self,
        input: Input,
        updates: &async_channel::Sender<Update>,
    ) -> Result<String> {
        self.verify_account(updates).await?;
        let mut params = serde_json::to_value(input)?;
        if self.account.is_some() {
            if params["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.trim() == "/compact")
            {
                ensure!(
                    params["content"]
                        .as_array()
                        .is_some_and(|parts| parts.len() == 1),
                    "Compaction cannot include attachments"
                );
                self.wire
                    .call("thread/compact/start", json!({"threadId":self.session}))
                    .await?;
                return self.wire.wait_for_turn(&self.session).await;
            }
            params = codex::turn_params(&self.session, params, None)?;
        }
        let result = self.wire.call("turn/start", params).await?;
        string(&result["turn"], "id")
    }

    async fn refresh_patch_approval(
        &mut self,
        item: &str,
        updates: &async_channel::Sender<Update>,
    ) -> Result<()> {
        let latest = self
            .turn
            .as_ref()
            .and_then(|turn| turn.projection.patches.get(item));
        let stale = self
            .pending
            .iter()
            .filter_map(|(ticket, (_, response))| {
                let Response::Patch {
                    item: target,
                    preview,
                    ..
                } = response
                else {
                    return None;
                };
                (target == item && Some(preview) != latest).then_some(*ticket)
            })
            .collect::<Vec<_>>();
        for ticket in stale {
            let Some((id, Response::Patch { reason, .. })) = self.pending.remove(&ticket) else {
                continue;
            };
            send(updates, Update::Withdraw(ticket)).await?;
            let Some(preview) = latest else {
                self.wire.reject(&id).await?;
                continue;
            };
            // Issuing a new ticket makes a click on the old diff harmless, even
            // when it was already enqueued as the replacement arrived.
            let (request, response) = question(
                "item/fileChange/requestApproval",
                &json!({"itemId":item,"patchPreview":preview,"reason":reason}),
            )?;
            self.next_ticket += 1;
            self.pending.insert(self.next_ticket, (id, response));
            send(updates, Update::Ask(self.next_ticket, request)).await?;
        }
        Ok(())
    }

    async fn settle(
        &mut self,
        completed: &Value,
        updates: &async_channel::Sender<Update>,
    ) -> Result<()> {
        let awaiting_interaction = !self.pending.is_empty();
        self.pending.clear();
        let turn = self.turn.take().context("Missing native turn")?;
        if let Some(steering) = turn.steering {
            send(
                updates,
                Update::Rejected(
                    steering.reply,
                    anyhow!("Turn ended before input was confirmed"),
                ),
            )
            .await?;
        }
        let result = match completed["status"].as_str() {
            Some("completed") => Ok(v1::StopReason::EndTurn),
            Some("interrupted") => Ok(v1::StopReason::Cancelled),
            _ => Err(anyhow!(
                "Native agent turn failed. Check provider authentication, model and usage limits."
            )),
        };
        if turn.prediction_eligible
            && !awaiting_interaction
            && turn.stopping.is_none()
            && matches!(result, Ok(v1::StopReason::EndTurn))
        {
            self.completed_turn = Some(turn.id);
        }
        send(updates, Update::Settled(turn.reply, result)).await
    }

    async fn frame(&mut self, frame: Value, updates: &async_channel::Sender<Update>) -> Result<()> {
        if frame.get("method").is_none() {
            return self.control_response(frame, updates).await;
        }
        let method = string(&frame, "method")?;
        let params = &frame["params"];
        let is_codex = self.account.is_some();
        if frame.get("id").is_none() && method == "prompt_suggestion" {
            if self.claude_suggestions
                && self.turn.is_none()
                && self
                    .completed_turn
                    .as_ref()
                    .is_some_and(|turn| params["turnId"] == *turn)
                && let Some(text) = params["text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty() && text.len() <= 8192)
            {
                self.completed_turn = None;
                send(updates, Update::Suggestion(text.to_owned())).await?;
            }
            return Ok(());
        }
        if method.starts_with("thread/sample/") && frame.get("id").is_none() {
            return Ok(());
        }
        if !is_codex && method == "disconnected" {
            bail!("Native SDK disconnected. Reopen this thread to resume.");
        }
        if method == "account/rateLimits/updated"
            && frame.get("id").is_none()
            && let Some(account) = &self.account
            && let Some(windows) = self.limits.update(&params["rateLimits"])
        {
            let plan = account.plan.clone();
            if self.limits.exhausted() {
                self.completed_turn = None;
                self.cancel_sample().await;
            }
            return send(
                updates,
                Update::Quota(language_model::AccountQuota {
                    plan,
                    windows,
                    ..Default::default()
                }),
            )
            .await;
        }
        if is_codex && method == "account/updated" {
            self.completed_turn = None;
            self.cancel_sample().await;
            ensure!(
                params["authMode"] == "chatgpt",
                "Codex authorization mode changed"
            );
            return self.verify_account(updates).await;
        }
        let matches_thread = !is_codex || params["threadId"] == self.session;
        let turn_id = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        let current = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn_id == Some(&turn.id));
        if let Some(id) = frame.get("id") {
            if !matches_thread
                || !current
                || self
                    .turn
                    .as_ref()
                    .is_none_or(|turn| turn.stopping.is_some())
                || (!id.is_string() && !id.is_number())
                || matches!(method.as_str(), "approve" | "form") == is_codex
            {
                return self.wire.reject(id).await;
            }
            ensure!(
                !self.pending.values().any(|(pending, _)| pending == id),
                "Duplicate pending approval"
            );
            let mut request = params.clone();
            if method == "item/fileChange/requestApproval" {
                let patch = self
                    .turn
                    .as_ref()
                    .and_then(|turn| turn.projection.patches.get(params["itemId"].as_str()?));
                request["patchPreview"] = json!(patch);
            }
            let Ok((question, response)) = question(&method, &request) else {
                self.wire.reject(id).await?;
                return send(
                    updates,
                    Update::Event(Event::Extension {
                        title: ui::t("The runtime requested an unsupported interaction. No access was granted.").to_owned(),
                    }),
                )
                .await;
            };
            self.next_ticket += 1;
            self.pending
                .insert(self.next_ticket, (id.clone(), response));
            return send(updates, Update::Ask(self.next_ticket, question)).await;
        }
        if !matches_thread {
            return Ok(());
        }
        if method == "serverRequest/resolved" || method == "withdraw" {
            let id = if is_codex {
                &params["requestId"]
            } else {
                &params["id"]
            };
            if let Some(ticket) = self
                .pending
                .iter()
                .find_map(|(ticket, (pending, _))| (pending == id).then_some(*ticket))
            {
                self.pending.remove(&ticket);
                self.resume_steering_timeout();
                send(updates, Update::Withdraw(ticket)).await?;
            }
            return Ok(());
        }
        if is_codex && matches!(method.as_str(), "thread/closed" | "thread/deleted") {
            bail!("Codex closed the current thread");
        }
        if is_codex && method == "thread/status/changed" {
            ensure!(
                params["status"]["type"] != "notLoaded",
                "Codex unloaded the current thread"
            );
            if let Some(turn) = &mut self.turn {
                turn.completion.observe(&method, params);
            }
            return Ok(());
        }
        if !current {
            return Ok(());
        }
        self.journal.record(turn_id, &frame);
        if method == "turn/completed" {
            return self.settle(&params["turn"], updates).await;
        }
        if is_codex
            && let Some(turn) = self.turn.as_mut()
            && !turn.projection.already_finished(params)
            && let Some(progress) = turn.completion.observe(&method, params)
        {
            send(updates, Update::Progress(progress)).await?;
        }
        let event = if is_codex {
            self.turn
                .as_mut()
                .context("Missing turn")?
                .projection
                .notification(&method, params)?
        } else if method == "event" {
            let turn = self.turn.as_mut().context("Missing turn")?;
            Some(sdk_event(params.clone(), &mut turn.projection.media)?)
        } else {
            None
        };
        if let Some(event) = event {
            send(updates, Update::Event(event)).await?;
        }
        if is_codex && method == "item/fileChange/patchUpdated" {
            self.refresh_patch_approval(&string(params, "itemId")?, updates)
                .await?;
        }
        Ok(())
    }
}

fn sdk_event(mut value: Value, budget: &mut super::media::Budget) -> Result<Event> {
    if value["type"] == "message" {
        let user = match value["role"].as_str() {
            Some("user") => true,
            Some("assistant") => false,
            _ => bail!("Unknown native message role"),
        };
        let content = value["content"]
            .as_array()
            .context("Missing native message content")?;
        let id = string(&value, "id")?;
        return Ok(Event::Message {
            id,
            user,
            content: budget.blocks(content),
        });
    }
    let images = value.get_mut("images").map(Value::take);
    let mut event: Event =
        serde_json::from_value(value).map_err(|_| anyhow!("Malformed native SDK event"))?;
    if let (Event::Tool { media, .. }, Some(Value::Array(images))) = (&mut event, images) {
        *media = budget.blocks(&images);
    }
    Ok(event)
}

async fn send(updates: &async_channel::Sender<Update>, update: Update) -> Result<()> {
    updates
        .send(update)
        .await
        .map_err(|_| anyhow!("Native session was closed"))
}

pub(super) fn pump(
    thread: WeakEntity<AcpThread>,
    commands: async_channel::Sender<Command>,
    incoming: async_channel::Receiver<Update>,
    worker: Task<Result<()>>,
    trust: std::rc::Weak<super::launch::Trust>,
    config: std::rc::Rc<super::domain::Config>,
    cx: &mut App,
) -> Task<()> {
    cx.spawn(async move |cx| {
        let mut waiting = HashMap::<u64, Pending>::default();
        let mut projection_failed = false;
        let mut count = 0;
        while let Ok(update) = incoming.recv().await {
            let result = thread.update(cx, |thread, cx| -> Result<()> {
                match update {
                    Update::Suggestion(text) => {
                        if let Some(submission) = config.prediction_submission.take()
                            && !commands.is_closed()
                            && acp_thread::prompt_suggestions_enabled(&NativeProvider::Claude.id().0, cx)
                            && trust.upgrade().is_some_and(|trust| trust.check(cx).is_ok())
                        {
                            thread.publish_prompt_suggestion(submission, Some(text), cx);
                        }
                    }
                    Update::Progress(progress) => thread.update_turn_progress(progress, cx),
                    Update::Plan(plan) => {
                        *config.plan.borrow_mut() = plan;
                        thread.update_reported_quota(None, cx);
                    }
                    Update::Quota(quota) => thread.update_reported_quota(Some(quota), cx),
                    Update::Event(event) => event.apply(thread, cx)?,
                    Update::Ask(ticket, question) => {
                        let answer = match question.present(thread, cx) {
                            Ok((id, answer)) => {
                                waiting.insert(ticket, id);
                                answer
                            }
                            Err(_) => {
                                Event::Extension {title:ui::t("The runtime requested an unsupported interaction. No access was granted.").to_owned()}.apply(thread,cx)?;
                                Task::ready(Value::Null)
                            }
                        };
                        let commands = commands.clone();
                        let trust = trust.clone();
                        cx.spawn(async move |_, cx| {
                            let answer = answer.await;
                            let Some(trust) = trust.upgrade() else {
                                return;
                            };
                            if cx.update(|cx| trust.check(cx)).is_err() {
                                commands.close();
                                return;
                            }
                            if commands
                                .send(Command::Answer { ticket, answer })
                                .await
                                .is_err()
                            {
                                log::trace!("Native session closed before permission response");
                            }
                        })
                        .detach();
                    }
                    Update::Withdraw(ticket) => {
                        if let Some(id) = waiting.remove(&ticket) {
                            id.withdraw(thread, cx);
                        }
                    }
                    Update::Rejected(reply, error) => {
                        if reply.send(Err(error)).is_err() {
                            log::trace!("Native request owner was released");
                        }
                    }
                    Update::Settled(reply, result) => {
                        let plan_id = acp::PlanId::new(super::domain::TURN_PLAN);
                        if thread.plan_by_id(&plan_id).is_some() {
                            thread.remove_plan(plan_id, cx);
                        }
                        let submission = if matches!(result, Ok(v1::StopReason::EndTurn)) && !reply.is_canceled() {
                            config.prediction_submission.get().filter(|id| Some(*id) == thread.latest_submission_id())
                        } else {
                            None
                        };
                        config.prediction_submission.set(submission);
                        for (_, id) in waiting.drain() {
                            id.withdraw(thread, cx);
                        }
                        if reply.send(result).is_err() {
                            log::trace!("Native turn owner was released");
                        }
                    }
                    Update::Steered(reply, content) => {
                        thread.upsert_local_user_message(
                            ClientUserMessageId::new(),
                            content,
                            cx,
                        )?;
                        if reply.send(Ok(v1::StopReason::EndTurn)).is_err() {
                            log::trace!("Native steering owner was released");
                        }
                    }
                }
                Ok(())
            });
            if !matches!(result, Ok(Ok(()))) {
                projection_failed = true;
                commands.close();
                break;
            }
            count += 1;
            if count == 64 {
                count = 0;
                smol::future::yield_now().await;
            }
        }
        commands.close();
        drop(incoming);
        if worker.await.is_err() || projection_failed {
            thread
                .update(cx, |thread, cx| {
                    for (_, id) in waiting.drain() {
                        id.withdraw(thread, cx);
                    }
                    thread.handle_connection_lost(cx);
                })
                .log_err();
        }
    })
}
