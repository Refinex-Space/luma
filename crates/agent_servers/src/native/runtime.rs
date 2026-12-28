pub(super) use super::interaction::Question;
use super::{
    NativeProvider,
    codex::{self, string},
    domain::{Event, Input, SessionInfo},
    interaction::{Pending, Response, question},
    launch::Launch,
    wire::Wire,
};
use super::{
    catalog::{ConfigurationEvent, NativeCommand, QuotaSnapshot},
    ide, operations,
};
use crate::session::{ConnectionState, Delivery, Execution, Origin, Reader, RequestKind};
use acp_thread::{AcpThread, ClientUserMessageId};
use agent_client_protocol::{v1::schema as v1, v2::schema as acp};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use collections::HashMap;
use futures::channel::oneshot;
use gpui::{App, Task, WeakEntity};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use std::{collections::VecDeque, path::PathBuf};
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
        submission: u64,
        input: Input,
        reply: Completion,
    },
    Steer {
        submission: u64,
        input: Input,
        content: Vec<acp::ContentBlock>,
        reply: Completion,
    },
    Interrupt(u64),
    AccessChanged,
    RefreshQuota,
    Operations {
        request: operations::Request,
        reply: oneshot::Sender<Result<operations::Outcome>>,
    },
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
    Quota(Box<QuotaSnapshot>),
    Configuration(ConfigurationEvent),
    Claude(Value),
    OpenCode(Value),
    Skills(Vec<NativeCommand>),
    Ide(u64, Question, ide::Permit),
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

struct Starting {
    request: u64,
    method: &'static str,
    submission: u64,
    prediction_eligible: bool,
    reply: Completion,
    stop: bool,
    deadline: Instant,
    early: VecDeque<Value>,
}

struct Turn {
    media: super::media::Budget,
    submission: u64,
    id: String,
    prediction_eligible: bool,
    reply: Completion,

    completion: codex::CompletionWatch,
    stopping: Option<(u64, Instant)>,
    steering: Option<Steering>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CodePolicy {
    ReadOnly,
    Editor,
    Tasks,
}

impl CodePolicy {
    fn allows_mutation(self, request: &crate::code::Request, resource: bool) -> bool {
        // workspaceWrite disables network access. A remote command or a
        // database change must not silently escape that boundary via the IDE.
        if request.runs() || (resource && request.action != "database.open_console") {
            self >= Self::Tasks
        } else {
            self >= Self::Editor
        }
    }

    fn from_sandbox(value: &Value) -> Self {
        match value["type"].as_str() {
            Some("dangerFullAccess") => Self::Tasks,
            Some("workspaceWrite") => Self::Editor,
            _ => Self::ReadOnly,
        }
    }
}

pub(super) struct Driver {
    wire: Wire,
    pub(super) authority: ide::Authority,
    projection: Option<codex::Projection>,
    cwd: PathBuf,
    ide_available: bool,
    claude: bool,
    open_code: bool,
    reconciling: bool,
    called: collections::HashSet<String>,
    starting: Option<Starting>,
    skills_read: Option<u64>,
    manual_quota: bool,
    plan_mode: bool,
    code_policy: CodePolicy,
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
    pub(super) fn bind_host(&mut self, project: u64, worktree: u64) {
        if let Some(projection) = &mut self.projection {
            projection.core.update(|state| {
                state.scope.host_entities = Some(crate::session::HostEntities { project, worktree })
            });
        }
    }

    pub(super) fn reader(&self) -> Option<Reader> {
        self.projection
            .as_ref()
            .map(|projection| projection.core.reader())
    }

    pub async fn open(
        provider: NativeProvider,
        launch: Launch,
        original: Option<String>,
        fork: bool,
        version: String,
        prompt_suggestions: bool,
    ) -> Result<(Self, SessionInfo)> {
        let cwd = launch.protocol_cwd();
        let executable = launch.executable.clone();
        let setting = |name: &str| {
            launch
                .command
                .get_envs()
                .find_map(|(key, value)| (key == name).then_some(value).flatten())
        };
        let key = setting("ANTHROPIC_API_KEY").map(super::launch::claude_identity);
        let trusted_config = setting("LUMA_CLAUDE_SDK_CONFIG").is_some_and(|value| value == "user");
        #[cfg(any(test, feature = "test-support"))]
        let fixture = setting("LUMA_CLAUDE_FIXTURE").is_some();
        let mut wire = Wire::spawn(launch)?;
        let instance = wire.instance_id();
        let (account, info, projection) = if provider == NativeProvider::Codex {
            let (account, info, projection) =
                codex::open(&mut wire, &cwd, original, fork, &version).await?;
            (Some(account), info, Some(projection))
        } else {
            let mut params =
                json!({"cwd":cwd,"sessionId":original,"fork":fork,"executable":executable});
            params["ideTool"] = ide::definition();
            params["codeTool"] = crate::code::definition();
            params["resourceTool"] = crate::resources::definition();
            if provider == NativeProvider::Claude {
                params["promptSuggestions"] = prompt_suggestions.into();
                params["trustedConfig"] = json!(if trusted_config { "user" } else { "isolated" });
            }
            let result = wire.call("open", params).await.with_context(|| match provider {
                NativeProvider::Claude => "Claude Agent SDK initialization failed. Check the API key and SDK installation.",
                _ => "OpenCode initialization failed. Check OpenCode 2, Node 22+ and the project's provider configuration.",
            })?;
            let ide_tool = match provider {
                NativeProvider::Claude => Some("mcp__luma__luma_project_overview_v1".to_owned()),
                NativeProvider::OpenCode => result["openCode"]["ideToolName"]
                    .as_str()
                    .filter(|name| {
                        name.len() <= 128
                            && name.starts_with("luma")
                            && name.ends_with("_luma_project_overview_v1")
                            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    })
                    .map(str::to_owned),
                NativeProvider::Codex => None,
            };
            let mut info: SessionInfo = serde_json::from_value(result)
                .map_err(|_| anyhow!("Invalid SDK session metadata"))?;
            let sdk_session = match provider {
                NativeProvider::Claude => info.claude.is_some(),
                NativeProvider::OpenCode => info.open_code.is_some(),
                NativeProvider::Codex => false,
            };
            if ide_tool.is_none() || !sdk_session {
                info.capabilities.retain(|cap| cap != "ide-read");
            }
            let mut projection = sdk_session.then(|| {
                super::events::Projection::sdk(
                    provider,
                    ide_tool,
                    instance,
                    &cwd,
                    &info,
                    original.filter(|_| fork),
                )
            });
            let mut history_turn: Option<String> = None;
            let mut budget = super::media::Budget::default();
            for mut frame in wire.queued() {
                ensure!(
                    frame["method"] == "history",
                    "Unexpected frame during SDK replay"
                );
                let params = frame["params"].take();
                let mut event = sdk_event(params.clone(), &mut budget)?;
                if let Some(projection) = &mut projection {
                    if history_turn.is_none()
                        || matches!(
                            event,
                            Event::User { .. } | Event::Message { user: true, .. }
                        )
                    {
                        if let Some(previous) = history_turn.take() {
                            projection.core.settle(
                                &previous,
                                Execution::Unconfirmed,
                                Origin::History,
                            );
                        }
                        let turn = format!("history:{}", info.history.len());
                        projection.begin(&turn, None, Origin::History)?;
                        history_turn = Some(turn);
                    }
                    let Some(mapped) = projection.sdk_event(event, &params, true) else {
                        continue;
                    };
                    event = mapped;
                }
                info.history.push(event);
            }
            // Some SDK versions restore a flattened prompt without a message ID.
            // Give it a session-local identity so the normal replay provenance
            // guard also covers embedded editor context in those prompts.
            for (index, event) in info.history.iter_mut().enumerate() {
                if let Event::User { id, .. } = event
                    && id.as_ref().is_none_or(String::is_empty)
                {
                    *id = Some(format!("history:{}:{index}", wire.instance_id()));
                }
            }
            if let (Some(turn), Some(projection)) = (history_turn, projection.as_mut()) {
                projection
                    .core
                    .settle(&turn, Execution::Unconfirmed, Origin::History);
            }
            (None, info, projection)
        };
        let claude = provider == NativeProvider::Claude && projection.is_some();
        let open_code = provider == NativeProvider::OpenCode && projection.is_some();
        let authority = if open_code {
            ide::Authority::open_code(instance)
        } else if claude {
            ide::Authority::claude(instance, key)
        } else {
            ide::Authority::new(instance)
        };
        #[cfg(any(test, feature = "test-support"))]
        let authority = if fixture && claude {
            ide::Authority::fixture(instance)
        } else {
            authority
        };
        let mut authority = authority;
        // Resource grants are ephemeral. Only a stable receiving profile can match
        // a local SSH policy across independent chat processes.
        let ssh_profile = if open_code {
            use sha2::{Digest as _, Sha256};
            info.model
                .as_ref()
                .map(|model| Sha256::digest(model.as_bytes()).into())
        } else if claude {
            key
        } else {
            account.as_ref().and_then(codex::Account::ssh_profile)
        };
        authority.ssh_profile = std::sync::Arc::new(std::sync::RwLock::new(ssh_profile));
        let journal = super::domain::Journal::for_instance(
            provider,
            info.session_id.clone(),
            wire.instance_id(),
        );
        let mut limits = codex::RateLimits::default();
        if account.as_ref().is_some_and(codex::Account::is_chatgpt) {
            limits.set_model(info.model.as_deref());
            limits.start_read(&mut wire, &info.session_id).await?;
        }
        Ok((
            Self {
                authority,
                claude,
                open_code,
                reconciling: false,
                projection,
                cwd,
                called: Default::default(),
                starting: None,
                skills_read: None,
                manual_quota: false,
                plan_mode: false,
                code_policy: CodePolicy::ReadOnly,
                ide_available: info.capabilities.iter().any(|cap| cap == "ide-read"),
                wire,
                account,
                limits,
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
        let mut updates = Outbox::new(updates);
        let result = smol::future::or(
            async {
                closing.await;
                Ok(())
            },
            self.drive(&commands, &mut updates),
        )
        .await;
        self.authority.revoke();
        if let Some(projection) = &mut self.projection {
            projection.core.disconnect(if result.is_err() {
                ConnectionState::Disconnected
            } else {
                ConnectionState::Closed
            });
        }
        if let Err(error) = &result
            && let Some(reply) = self
                .turn
                .take()
                .map(|turn| turn.reply)
                .or_else(|| self.starting.take().map(|start| start.reply))
        {
            send(
                &mut updates,
                Update::Settled(reply, Err(anyhow!("{error}"))),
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
        updates: &mut Outbox,
    ) -> Result<()> {
        enum Incoming {
            Frame(Result<Value>),
            Command(Option<Command>),
            CancelSample,
            Timeout,
        }
        loop {
            updates.flush()?;
            ensure!(
                !self.claude || self.authority.is_current(),
                "Claude identity changed. Reopen the session."
            );
            if self
                .account
                .as_ref()
                .is_some_and(|account| !account.is_current())
            {
                bail!("Codex identity changed. Reopen this session.");
            }
            let access_deadline = self
                .pending
                .values()
                .filter_map(|(_, answer)| match answer {
                    Response::Ide(permit) => Some(permit.deadline),
                    _ => None,
                })
                .min();
            let quota_deadline = self.limits.deadline();
            let backlog_deadline =
                (!updates.queue.is_empty()).then(|| Instant::now() + Duration::from_millis(2));
            let identity_deadline = (self.claude || self.account.is_some())
                .then(|| Instant::now() + Duration::from_secs(1));
            let starting_deadline = self.starting.as_ref().map(|start| start.deadline);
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
                .chain(quota_deadline)
                .chain(access_deadline)
                .chain(backlog_deadline)
                .chain(identity_deadline)
                .chain(starting_deadline)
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
            ensure!(
                !self
                    .account
                    .as_ref()
                    .is_some_and(|account| !account.is_current()),
                "Codex identity changed. Reopen this session."
            );
            match incoming {
                Incoming::Frame(frame) => self.frame(frame?, updates).await?,
                Incoming::Command(Some(command)) => self.command(command, updates).await?,
                Incoming::Command(None) => return Ok(()),
                Incoming::CancelSample => self.cancel_sample().await,
                Incoming::Timeout
                    if deadline == backlog_deadline || deadline == identity_deadline =>
                {
                    continue;
                }
                Incoming::Timeout if deadline == quota_deadline => {
                    if self.limits.expire() {
                        self.publish_quota(updates).await?;
                    }
                }
                Incoming::Timeout if deadline == access_deadline => {
                    self.withdraw_ide(updates).await?
                }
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
            if let (Some(turn), Some(projection)) = (&self.turn, &mut self.projection)
                && turn.completion.exhausted()
                && turn.stopping.is_none()
                && projection
                    .core
                    .reader()
                    .with(|state| state.execution() != Some(Execution::Unconfirmed))
            {
                projection
                    .core
                    .edit_turn(|current| current.state = Execution::Unconfirmed);
                send(
                    updates,
                    Update::Event(Event::Extension {
                        title: ui::t(
                            "Completion unconfirmed. Check the original session before retrying.",
                        )
                        .into(),
                    }),
                )
                .await?;
            }
        }
    }

    async fn cancel_sample(&mut self) {
        if let Some(sample) = self.sample.take() {
            sample.cancel(&mut self.wire).await;
        }
    }

    async fn command(&mut self, command: Command, updates: &mut Outbox) -> Result<()> {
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
            Command::Operations { request, reply } => {
                if reply.is_canceled() {
                    return Ok(());
                }
                if self.starting.is_some() || self.turn.is_some() || self.account.is_none() {
                    if reply
                        .send(Err(anyhow!("Wait for an idle Codex session")))
                        .is_err()
                    {
                        log::trace!("Operation cancelled");
                    }
                    return Ok(());
                }
                self.cancel_sample().await;
                self.verify_account(updates).await?;
                if reply.is_canceled() {
                    return Ok(());
                }
                let outcome = operations::execute(
                    &mut self.wire,
                    &self.session,
                    &self.cwd,
                    request,
                    self.account.as_ref().context("Missing Codex account")?,
                )
                .await;
                let reload = outcome
                    .as_ref()
                    .is_ok_and(|result| result.requires_reload());
                let unconfirmed = matches!(&outcome, Ok(operations::Outcome::Unconfirmed));
                if reply.send(outcome).is_err() {
                    log::trace!("Session operation owner was released");
                }
                ensure!(
                    !unconfirmed,
                    "Result unconfirmed. Reopen and verify before retrying."
                );
                ensure!(!reload, "The runtime history changed. Reopen the session.");
            }
            Command::RefreshQuota => {
                if self
                    .account
                    .as_ref()
                    .is_some_and(codex::Account::is_chatgpt)
                {
                    self.manual_quota = true;
                    self.limits
                        .start_read(&mut self.wire, &self.session)
                        .await?;
                    self.publish_quota(updates).await?;
                }
            }
            Command::AccessChanged => self.withdraw_ide(updates).await?,
            Command::Prompt {
                submission,
                input,
                reply,
            } => {
                self.completed_turn = None;
                self.cancel_sample().await;
                if self.turn.is_some() || self.starting.is_some() {
                    return send(
                        updates,
                        Update::Rejected(reply, anyhow!("A native turn is already active")),
                    )
                    .await;
                }
                if let Some(projection) = &mut self.projection {
                    projection.core.update(|state| {
                        state.submitting = Some(submission);
                        state.submissions.insert(submission, Delivery::Pending);
                    });
                }
                let prediction_eligible = input.plain_prompt
                    && (self.can_sample
                        || self.claude_suggestions && input.prompt_suggestions == Some(true));
                let prepared = self.prepare(input, updates).await;
                let (method, params) = match prepared {
                    Ok(result) => result,
                    Err(error) => {
                        if self.account.is_some() && error.is::<InvalidInput>() {
                            self.rejected(submission, reply, error, updates).await?;
                            return Ok(());
                        }
                        send(updates, Update::Settled(reply, Err(error))).await?;
                        bail!("Native turn could not start");
                    }
                };
                self.code_policy = CodePolicy::from_sandbox(&params["sandboxPolicy"]);
                let request = self.wire.control(method, params).await?;
                self.starting = Some(Starting {
                    request,
                    method,
                    submission,
                    prediction_eligible,
                    reply,
                    stop: false,
                    deadline: Instant::now() + Duration::from_secs(15),
                    early: VecDeque::new(),
                });
            }
            Command::Steer {
                submission,
                input,
                content,
                reply,
            } => {
                self.verify_account(updates).await?;
                let Some(turn) = self.turn.as_mut().filter(|turn| {
                    turn.submission == submission
                        && turn.stopping.is_none()
                        && turn.steering.is_none()
                }) else {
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
                if let Some(projection) = &mut self.projection {
                    projection
                        .core
                        .update(|state| state.steering = Some(Delivery::Pending));
                }
                turn.steering = Some(Steering {
                    id,
                    reply,
                    content,
                    deadline: Instant::now() + Duration::from_secs(120),
                });
            }
            Command::Interrupt(submission) => self.stop(submission, updates).await?,
            Command::Answer { ticket, answer } => {
                ensure!(
                    !self
                        .account
                        .as_ref()
                        .is_some_and(|account| !account.is_current()),
                    "Codex identity changed. Reopen this session."
                );
                if let Some((id, response)) = self.pending.remove(&ticket) {
                    self.withdraw_fact(ticket);
                    self.resume_steering_timeout();
                    let result = if let Response::Ide(permit) = response {
                        if permit.valid(self.wire.instance_id())
                            && !self.reconciling
                            && (self.claude
                                || self.open_code
                                || self
                                    .account
                                    .as_ref()
                                    .is_some_and(codex::Account::is_current))
                        {
                            if permit.code_request().is_some() {
                                permit.code_result(answer)
                            } else {
                                permit.result(
                                    answer
                                        .as_u64()
                                        .and_then(|count| usize::try_from(count).ok())
                                        .ok_or(if answer == false {
                                            "IDE read denied"
                                        } else {
                                            "Project index unavailable"
                                        }),
                                )
                            }
                        } else {
                            permit.result(Err("IDE read withdrawn"))
                        }
                    } else {
                        response.result(answer)
                    };
                    self.wire.write(json!({"id":id,"result":result})).await?;
                }
            }
        }
        Ok(())
    }

    async fn stop(&mut self, submission: u64, updates: &mut Outbox) -> Result<()> {
        if let Some(starting) = self
            .starting
            .as_mut()
            .filter(|start| start.submission == submission)
        {
            if (self.claude || self.open_code) && !starting.stop {
                self.wire
                    .control("turn/cancelStart", json!({"request":starting.request}))
                    .await?;
            }
            starting.stop = true;
            return Ok(());
        }
        let Some(turn) = self
            .turn
            .as_mut()
            .filter(|turn| turn.submission == submission && turn.stopping.is_none())
        else {
            return Ok(());
        };
        // Invalidate foreground permits before yielding to a slow writer.
        for (_, response) in self.pending.values() {
            response.withdraw();
        }
        self.completed_turn = None;
        if let Some(steering) = turn.steering.take() {
            send(
                updates,
                Update::Rejected(steering.reply, anyhow!("Interrupted before confirmation")),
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
        if let Some(projection) = &mut self.projection {
            projection
                .core
                .edit_turn(|turn| turn.state = Execution::Stopping);
            projection.core.update(|state| state.pending.clear());
        }
        for (ticket, _) in self.pending.drain() {
            send(updates, Update::Withdraw(ticket)).await?;
        }
        Ok(())
    }

    fn withdraw_fact(&mut self, ticket: u64) {
        if let Some(projection) = &mut self.projection {
            projection.core.update(|state| {
                state.pending.remove(&ticket);
            });
        }
    }

    fn register(&mut self, ticket: u64, item: Option<String>, kind: RequestKind) {
        if let (Some(projection), Some(turn)) = (&mut self.projection, &self.turn) {
            projection.core.update(|state| {
                state.pending.insert(
                    ticket,
                    crate::session::Pending {
                        ticket,
                        turn: turn.id.clone(),
                        item,
                        kind,
                    },
                );
            });
        }
    }

    async fn withdraw_ide(&mut self, updates: &mut Outbox) -> Result<()> {
        let tickets = self
            .pending
            .iter()
            .filter_map(|(ticket, (_, response))| match response {
                Response::Ide(permit) if !permit.valid(self.wire.instance_id()) => Some(*ticket),
                _ => None,
            })
            .collect::<Vec<_>>();
        for ticket in tickets {
            if let Some((id, _)) = self.pending.remove(&ticket) {
                self.withdraw_fact(ticket);
                send(updates, Update::Withdraw(ticket)).await?;
                self.wire.write(json!({"id":id,"result":ide::response(Err("IDE approval expired or was revoked"))})).await?;
            }
        }
        self.resume_steering_timeout();
        Ok(())
    }

    async fn publish_quota(&mut self, updates: &mut Outbox) -> Result<()> {
        if let Some(account) = &self.account {
            let quota = self.limits.snapshot(account.plan.clone());
            if !quota.is_empty() || self.manual_quota || quota.clear_previous {
                send(updates, Update::Quota(Box::new(quota))).await?;
            }
        }
        Ok(())
    }

    async fn rejected(
        &mut self,
        submission: u64,
        reply: Completion,
        error: anyhow::Error,
        updates: &mut Outbox,
    ) -> Result<()> {
        if let Some(projection) = &mut self.projection {
            projection.core.update(|state| {
                state.submitting = None;
                state.submissions.insert(submission, Delivery::Rejected);
            });
            send(updates, Update::Configuration(ConfigurationEvent::Rejected)).await?;
        }
        send(updates, Update::Rejected(reply, error)).await
    }

    async fn started(
        &mut self,
        start: Starting,
        frame: &Value,
        updates: &mut Outbox,
    ) -> Result<()> {
        if let Some(error) = frame.get("error") {
            let code = error["code"].as_i64().context("Malformed runtime error")?;
            ensure!(frame.get("result").is_none(), "Ambiguous turn receipt");
            let message = if self.open_code {
                ui::t(
                    "OpenCode did not submit your message. Check the agent, model and variant before retrying.",
                )
            } else if self.claude {
                ui::t(
                    "Claude did not submit your message. Check the model and permissions before retrying.",
                )
            } else {
                ui::t(
                    "Codex declined this request. Check the model, reasoning effort and permissions before retrying.",
                )
            };
            return self
                .rejected(
                    start.submission,
                    start.reply,
                    anyhow!("{message} ({} {code})", start.method),
                    updates,
                )
                .await;
        }
        let result = &frame["result"];
        if start.method == "review/start" {
            ensure!(
                result["reviewThreadId"] == self.session,
                "Unexpected review thread"
            );
        }
        self.wire.restore(start.early);
        let id = if start.method == "thread/compact/start" {
            self.wire.wait_for_turn(&self.session).await?
        } else {
            string(&result["turn"], "id")?
        };
        if let Some(projection) = &mut self.projection {
            projection.begin(&id, Some(start.submission), Origin::Live)?;
            if start.method == "turn/start" && !self.claude && !self.open_code {
                send(updates, Update::Configuration(ConfigurationEvent::Accepted)).await?;
            }
        }
        self.called.clear();
        self.turn = Some(Turn {
            media: Default::default(),
            submission: start.submission,
            id,
            prediction_eligible: start.prediction_eligible,
            reply: start.reply,
            stopping: None,
            steering: None,
            completion: Default::default(),
        });
        if start.stop {
            self.stop(start.submission, updates).await?;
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

    async fn control_response(&mut self, frame: Value, updates: &mut Outbox) -> Result<()> {
        let id = frame["id"]
            .as_u64()
            .context("Missing native control response ID")?;
        if self
            .starting
            .as_ref()
            .is_some_and(|start| start.request == id)
        {
            let start = self.starting.take().context("Missing pending start")?;
            return self.started(start, &frame, updates).await;
        }
        if self.skills_read == Some(id) {
            self.skills_read = None;
            if frame["result"]["data"].is_array() {
                send(
                    updates,
                    Update::Skills(codex::commands_from_skills(&frame["result"], &self.cwd)?),
                )
                .await?;
            }
            return Ok(());
        }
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
            return self
                .settle(&recovered, Origin::Reconciliation, updates)
                .await;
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
            if let Some(projection) = &mut self.projection {
                projection.core.update(|state| {
                    state.steering = Some(if frame.get("error").is_some() {
                        Delivery::Rejected
                    } else if frame["result"]["turnId"] == turn.id {
                        Delivery::Delivered
                    } else {
                        Delivery::Unconfirmed
                    })
                });
            }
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

    async fn verify_account(&mut self, updates: &mut Outbox) -> Result<()> {
        if let Some(current) = &self.account {
            let account = codex::account(&mut self.wire).await?;
            ensure!(
                account.identity_matches(current),
                "Codex account changed. Reopen the session."
            );
            if account.plan != current.plan {
                self.limits = Default::default();
                send(updates, Update::Plan(account.plan.clone())).await?;
                if account.is_chatgpt() {
                    self.limits
                        .start_read(&mut self.wire, &self.session)
                        .await?;
                }
            }
            self.account = Some(account);
        }
        Ok(())
    }

    async fn prepare(
        &mut self,
        input: Input,
        updates: &mut Outbox,
    ) -> Result<(&'static str, Value)> {
        self.verify_account(updates).await?;
        let mut params = serde_json::to_value(input)?;
        if self.open_code {
            self.authority
                .observe_open_code_model(params["model"].as_str(), "requested")?;
        }
        if self.account.is_some() {
            let prompt = params["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if matches!(prompt.as_str(), "/compact" | "/review") {
                if !params["content"]
                    .as_array()
                    .is_some_and(|items| items.len() == 1)
                {
                    return Err(InvalidInput.into());
                }
                if prompt == "/compact" {
                    return Ok(("thread/compact/start", json!({"threadId":self.session})));
                }
                // review/start inherits the server's last effective sandbox. A
                // local picker change only applies on the next turn/start.
                if params["permissionMode"] != "read-only"
                    || !self
                        .reader()
                        .is_some_and(|reader| reader.with(|state| state.read_only_verified))
                {
                    return Err(InvalidInput.into());
                }
                return Ok((
                    "review/start",
                    json!({"threadId":self.session,"target":{"type":"uncommittedChanges"},"delivery":"inline"}),
                ));
            }
            if params["permissionMode"] != "read-only"
                && let Some(projection) = &mut self.projection
            {
                projection
                    .core
                    .update(|state| state.read_only_verified = false);
            }
            self.limits.set_model(params["model"].as_str());
            params = codex::turn_params(&self.session, params, None)?;
            if self.ide_available && (self.plan_mode || prompt.starts_with("/plan ")) {
                let plan = prompt.starts_with("/plan ");
                if plan {
                    if params["input"]
                        .as_array()
                        .is_none_or(|items| items.len() != 1)
                    {
                        return Err(InvalidInput.into());
                    }
                    params["input"][0]["text"] = json!(prompt.trim_start_matches("/plan ").trim());
                }
                params["collaborationMode"] = json!({"mode":if plan{"plan"}else{"default"},"settings":{
                    "model":params["model"],"reasoning_effort":params["effort"],"developer_instructions":null}});
                self.plan_mode = plan;
            }
        }
        Ok(("turn/start", params))
    }

    async fn refresh_patch_approval(&mut self, item: &str, updates: &mut Outbox) -> Result<()> {
        let latest = self
            .projection
            .as_ref()
            .and_then(|projection| projection.patches.get(item))
            .cloned();
        let current_revision = self
            .projection
            .as_ref()
            .and_then(|projection| projection.patch_revisions.get(item))
            .copied()
            .unwrap_or_default();
        let stale = self
            .pending
            .iter()
            .filter_map(|(ticket, (_, response))| {
                let Response::Patch {
                    item: target,
                    revision,
                    preview,
                    ..
                } = response
                else {
                    return None;
                };
                (target == item
                    && (*revision != current_revision || Some(preview) != latest.as_ref()))
                .then_some(*ticket)
            })
            .collect::<Vec<_>>();
        for ticket in stale {
            let Some((id, Response::Patch { reason, .. })) = self.pending.remove(&ticket) else {
                continue;
            };
            self.withdraw_fact(ticket);
            send(updates, Update::Withdraw(ticket)).await?;
            let Some(preview) = &latest else {
                self.wire.reject(&id).await?;
                continue;
            };
            // Issuing a new ticket makes a click on the old diff harmless, even
            // when it was already enqueued as the replacement arrived.
            let (request, response) = question(
                "item/fileChange/requestApproval",
                &json!({"itemId":item,"patchPreview":preview,"patchRevision":current_revision,"reason":reason}),
            )?;
            let request = request.for_tool(
                self.projection
                    .as_ref()
                    .and_then(|projection| projection.existing_tool_key(item)),
            );
            self.next_ticket += 1;
            self.register(
                self.next_ticket,
                Some(item.to_owned()),
                RequestKind::Approval,
            );
            self.pending.insert(self.next_ticket, (id, response));
            send(updates, Update::Ask(self.next_ticket, request)).await?;
        }
        Ok(())
    }

    async fn settle(
        &mut self,
        completed: &Value,
        origin: Origin,
        updates: &mut Outbox,
    ) -> Result<()> {
        let awaiting_interaction = !self.pending.is_empty();
        for (_, response) in self.pending.values() {
            response.withdraw();
        }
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
        if let Some(projection) = &mut self.projection {
            let status = match completed["status"].as_str() {
                Some("completed") => Execution::Succeeded,
                Some("interrupted") => Execution::Cancelled,
                Some("failed") => Execution::Failed,
                _ => Execution::Unconfirmed,
            };
            if self.claude || self.open_code {
                projection.finish_sdk_text(status == Execution::Succeeded);
            }
            ensure!(
                projection.core.settle(&turn.id, status, origin),
                "Mismatched turn settlement"
            );
        }
        if self.open_code {
            self.reconciling = false;
            send(updates, Update::Progress(None)).await?;
        }
        let result = match completed["status"].as_str() {
            Some("completed") => Ok(v1::StopReason::EndTurn),
            Some("interrupted") => Ok(v1::StopReason::Cancelled),
            Some("unconfirmed") if self.open_code => Err(anyhow!(ui::t(
                "Result unconfirmed. Reopen and verify before retrying."
            ))),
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

    async fn frame(&mut self, frame: Value, updates: &mut Outbox) -> Result<()> {
        if let Some(account) = &self.account
            && account.is_chatgpt()
            && self.limits.consume(&frame, account.workspace_id.as_deref())
        {
            if self.limits.exhausted() {
                self.completed_turn = None;
                self.cancel_sample().await;
            }
            self.publish_quota(updates).await?;
            if self.limits.deadline().is_none() {
                self.manual_quota = false;
            }
            return Ok(());
        }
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
        if is_codex && method == "account/updated" && frame.get("id").is_none() {
            self.completed_turn = None;
            self.cancel_sample().await;
            let current = self.account.as_ref().context("Missing account")?;
            ensure!(
                current.is_chatgpt() && params["authMode"] == "chatgpt",
                "Codex identity changed. Reopen this session."
            );
            let account = codex::account(&mut self.wire).await?;
            ensure!(
                (account.workspace_id.is_some() && account.identity_matches(current))
                    || (params["reason"] == "workspaceRoutingReady"
                        && account.routing_ready_matches(current)),
                "Codex account changed. Reopen this session."
            );
            self.limits = Default::default();
            send(updates, Update::Plan(account.plan.clone())).await?;
            self.account = Some(account);
            self.limits
                .start_read(&mut self.wire, &self.session)
                .await?;
            return Ok(());
        }
        if is_codex && method == "skills/changed" && frame.get("id").is_none() {
            if self.skills_read.is_none() && self.wire.can_probe() {
                self.skills_read = Some(
                    self.wire
                        .control("skills/list", json!({"cwds":[self.cwd]}))
                        .await?,
                );
            }
            return Ok(());
        }
        if let Some(start) = &mut self.starting
            && params["threadId"] == self.session
            && method == "serverRequest/resolved"
            && frame.get("id").is_none()
        {
            start.early.retain(|pending| {
                pending
                    .get("id")
                    .is_none_or(|id| *id != params["requestId"])
            });
            return Ok(());
        }
        if let Some(start) = &mut self.starting
            && params["threadId"] == self.session
            && (params.get("turnId").is_some() || params["turn"]["id"].is_string())
        {
            ensure!(
                start.early.len() < 256,
                "Too many events before the turn receipt"
            );
            start.early.push_back(frame);
            return Ok(());
        }
        let matches_thread = if is_codex {
            params["threadId"] == self.session
        } else if self.open_code && (frame.get("id").is_some() || method == "event") {
            params["sessionId"] == self.session
        } else {
            true
        };
        let turn_id = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        let current = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn_id == Some(&turn.id));
        if let Some(id) = frame.get("id") {
            if !matches_thread
                || self.reconciling
                || !current
                || self
                    .turn
                    .as_ref()
                    .is_none_or(|turn| turn.stopping.is_some())
                || (!id.is_string() && !id.is_number())
                || !(if is_codex {
                    !matches!(method.as_str(), "approve" | "form" | "ide/read")
                } else {
                    matches!(method.as_str(), "approve" | "form")
                        || ((self.claude || self.open_code) && method == "ide/read")
                })
            {
                return self.wire.reject(id).await;
            }
            ensure!(
                !self.pending.values().any(|(pending, _)| pending == id),
                "Duplicate pending approval"
            );
            ensure!(self.pending.len() < 128, "Too many pending native requests");
            if method == "item/tool/call" && is_codex
                || method == "ide/read" && (self.claude || self.open_code)
            {
                let resource = params["tool"] == crate::resources::NAME;
                let code = resource || params["tool"] == crate::code::NAME;
                let mut operation = None;
                let call = (|| {
                    if !code {
                        return ide::validate(params);
                    }
                    ensure!(
                        params["namespace"].is_null() && params["parentId"].is_null(),
                        "Invalid code scope"
                    );
                    let request = if resource {
                        crate::resources::parse(&params["arguments"])?
                    } else {
                        crate::code::Request::parse(&params["arguments"])?
                    };
                    if request.writes() {
                        let allowed = if is_codex {
                            self.code_policy.allows_mutation(&request, resource)
                        } else {
                            params["codeEdits"] == true && !request.runs()
                        };
                        ensure!(!self.plan_mode && allowed, "read_only");
                    }
                    let id = string(params, "callId")?;
                    ensure!(
                        !id.is_empty() && id.len() <= 256,
                        "Invalid IDE call identifier"
                    );
                    operation = Some(request);
                    Ok(id)
                })()
                .and_then(|call| {
                    if self.claude || self.open_code {
                        ensure!(
                            params["sessionId"] == self.session
                                && (params["parentId"].is_null() || params["parentId"].is_string())
                                && self.projection.as_mut().is_some_and(|projection| projection
                                    .consume_ide_call(
                                        &call,
                                        params["parentId"].as_str(),
                                        params["tool"].as_str().unwrap_or_default()
                                    )),
                            "Unknown or stale IDE call"
                        );
                    }
                    Ok(call)
                });
                let permit = self.authority.issue().filter(|_| self.ide_available);
                let result = match (call, permit) {
                    (Ok(call), Some(permit))
                        if self.called.len() < 256 && self.called.insert(call.clone()) =>
                    {
                        let permit = permit.with_code(operation).structured(
                            self.claude
                                || self.open_code
                                || params["supportedResultFormat"] == "structuredContent",
                        );
                        self.next_ticket += 1;
                        let question = Question::Permission {
                            title: ui::t("IDE project overview").to_owned(),
                            detail: ui::t("Share only the indexed file count for this project with this session. No names or file contents.").to_owned(),
                            turn_scope: false,
                            tool_key: None,
                        };
                        self.register(self.next_ticket, Some(call), RequestKind::IdeRead);
                        self.pending.insert(
                            self.next_ticket,
                            (id.clone(), Response::Ide(permit.clone())),
                        );
                        return send(updates, Update::Ide(self.next_ticket, question, permit))
                            .await;
                    }
                    (Err(error), _) if code && !is_codex => {
                        json!({"success":false, "errorMessage":if error.to_string()=="read_only" {"read_only"}else{"invalid_arguments"}})
                    }
                    (Err(error), _) => ide::response(Err(&error.to_string())),
                    _ => ide::response(Err("IDE access unavailable, revoked or duplicate call")),
                };
                return self.wire.write(json!({"id":id,"result":result})).await;
            }
            let mut request = params.clone();
            if method == "item/fileChange/requestApproval" {
                let patch = self
                    .projection
                    .as_ref()
                    .and_then(|projection| projection.patches.get(params["itemId"].as_str()?));
                request["patchPreview"] = json!(patch);
                request["patchRevision"] = json!(self.projection.as_ref().and_then(|projection| {
                    projection.patch_revisions.get(params["itemId"].as_str()?)
                }));
            }
            let Ok((question, response)) = question(&method, &request) else {
                self.wire.reject(id).await?;
                let title = if matches!(
                    method.as_str(),
                    "item/tool/requestUserInput" | "mcpServer/elicitation/request" | "form"
                ) {
                    ui::t(
                        "This form is unsupported. For sign-in, use /login or the provider’s official client.",
                    )
                } else {
                    ui::t(
                        "The runtime requested an unsupported interaction. No access was granted.",
                    )
                };
                return send(
                    updates,
                    Update::Event(Event::Extension {
                        title: title.to_owned(),
                    }),
                )
                .await;
            };
            let question =
                question.for_tool(self.projection.as_ref().and_then(|projection| {
                    projection.existing_tool_key(params["itemId"].as_str()?)
                }));
            self.next_ticket += 1;
            self.register(
                self.next_ticket,
                params["itemId"].as_str().map(str::to_owned),
                match question {
                    Question::Form { .. } => RequestKind::Question,
                    _ => RequestKind::Approval,
                },
            );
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
                if let Some((_, response)) = self.pending.remove(&ticket) {
                    response.withdraw();
                }
                self.withdraw_fact(ticket);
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
        if is_codex && matches!(method.as_str(), "thread/reverted" | "thread/archived") {
            bail!("Codex history changed. Reopen this session before continuing.");
        }
        if is_codex && method == "thread/settings/updated" {
            let settings = &params["threadSettings"];
            ensure!(
                settings["modelProvider"] == "openai"
                    && settings["cwd"]
                        .as_str()
                        .is_some_and(|cwd| std::path::Path::new(cwd) == self.cwd),
                "Codex provider or project changed"
            );
            // A server update may tighten, but must never widen, the scope
            // requested for this turn. Retire approvals issued under the old scope.
            let effective = CodePolicy::from_sandbox(&settings["sandboxPolicy"]);
            if effective < self.code_policy {
                self.code_policy = effective;
                self.authority.invalidate_pending();
                self.withdraw_ide(updates).await?;
            }
            if let Some(projection) = &mut self.projection {
                projection.core.update(|state| {
                    state.read_only_verified = settings["sandboxPolicy"]["type"] == "readOnly"
                        && settings["sandboxPolicy"]["networkAccess"] == false
                        && settings["approvalPolicy"] == "on-request"
                        && settings["approvalsReviewer"] == "user";
                });
            }
            self.limits.set_model(settings["model"].as_str());
            self.publish_quota(updates).await?;
            return send(
                updates,
                Update::Configuration(ConfigurationEvent::settings(settings)),
            )
            .await;
        }
        if is_codex
            && matches!(
                method.as_str(),
                "thread/goal/updated" | "thread/goal/cleared"
            )
        {
            if let Some(projection) = &mut self.projection {
                projection.core.update(|state| {
                    state.goal = params["goal"]["objective"].as_str().map(str::to_owned)
                });
            }
            return send(updates, Update::Event(Event::Refresh)).await;
        }
        if self.open_code && method == "event" {
            match params["type"].as_str() {
                Some("delivery") if current => {
                    let value = string(params, "state")?;
                    let reconnect = value == "reconciling";
                    if reconnect && !self.reconciling {
                        self.authority.invalidate_pending();
                        for (ticket, (_, answer)) in self.pending.drain() {
                            answer.withdraw();
                            send(updates, Update::Withdraw(ticket)).await?;
                        }
                        self.resume_steering_timeout();
                    }
                    self.reconciling = reconnect;
                    if let Some(projection) = &mut self.projection {
                        projection.open_code_delivery(&value);
                    }
                    send(
                        updates,
                        Update::Progress(
                            reconnect.then_some(acp_thread::TurnProgress::Reconnecting),
                        ),
                    )
                    .await?;
                    return send(updates, Update::OpenCode(params.clone())).await;
                }
                Some("delivery") => return Ok(()),
                Some("accounting" | "configuration" | "catalog" | "commands") => {
                    if !current && turn_id.is_some() {
                        return Ok(());
                    }
                    if params["type"] == "configuration" {
                        self.authority.observe_open_code_model(
                            params["model"].as_str(),
                            params["state"].as_str().unwrap_or("unconfirmed"),
                        )?;
                        self.withdraw_ide(updates).await?;
                    }
                    if matches!(params["type"].as_str(), Some("catalog" | "commands"))
                        && params["commands"].is_array()
                    {
                        let commands = serde_json::from_value(params["commands"].clone())
                            .context("Malformed OpenCode commands")?;
                        send(updates, Update::Skills(commands)).await?;
                    }
                    return send(updates, Update::OpenCode(params.clone())).await;
                }
                _ => {}
            }
        }
        if self.claude && method == "event" {
            ensure!(
                params.get("sessionId").is_none_or(|id| id == &self.session),
                "Claude session changed"
            );
            if matches!(
                params["type"].as_str(),
                Some("commands" | "catalog" | "configuration" | "accounting")
            ) {
                if !current
                    && turn_id.is_some()
                    && matches!(
                        params["type"].as_str(),
                        Some("configuration" | "accounting")
                    )
                {
                    return Ok(());
                }
                if matches!(params["type"].as_str(), Some("commands" | "catalog"))
                    && params["commands"].is_array()
                {
                    let commands = serde_json::from_value(params["commands"].clone())
                        .context("Malformed Claude commands")?;
                    send(updates, Update::Skills(commands)).await?;
                }
                return send(updates, Update::Claude(params.clone())).await;
            }
            if !current {
                if params["type"] == "tool"
                    && let Some(turn_id) = turn_id
                    && let Some(projection) = self.projection.as_mut()
                    && let Some(event) = projection.late_task(
                        turn_id,
                        serde_json::from_value(params.clone()).context("Malformed Claude task")?,
                        params["final"] == true,
                    )
                {
                    send(updates, Update::Event(event)).await?;
                } else if params["type"] == "usage" && turn_id.is_none() && self.turn.is_none() {
                    send(
                        updates,
                        Update::Event(
                            serde_json::from_value(params.clone())
                                .context("Malformed Claude usage")?,
                        ),
                    )
                    .await?;
                }
                return Ok(());
            }
        }
        if !current || method == "item/reasoning/textDelta" {
            return Ok(());
        }
        if is_codex && method == "model/rerouted" {
            self.limits.set_model(params["toModel"].as_str());
            self.publish_quota(updates).await?;
            send(
                updates,
                Update::Configuration(ConfigurationEvent::Rerouted(string(params, "toModel")?)),
            )
            .await?;
        }
        self.journal.record(turn_id, &frame);
        if method == "turn/completed" {
            ensure!(
                params["turn"]["id"].as_str() == turn_id,
                "Mismatched completion id"
            );
            return self.settle(&params["turn"], Origin::Live, updates).await;
        }
        if is_codex
            && let Some(turn) = self.turn.as_mut()
            && self
                .projection
                .as_ref()
                .is_some_and(|projection| !projection.already_finished(params))
            && let Some(progress) = turn.completion.observe(&method, params)
        {
            if let Some(projection) = &mut self.projection {
                projection.core.update(|state| {
                    state.connection = if progress == Some(acp_thread::TurnProgress::Reconnecting) {
                        ConnectionState::Reconnecting
                    } else {
                        ConnectionState::Ready
                    };
                    if let Some(turn) = state
                        .turns
                        .last_mut()
                        .filter(|turn| turn.state != Execution::Stopping)
                    {
                        turn.state = if matches!(
                            progress,
                            Some(
                                acp_thread::TurnProgress::Finalizing
                                    | acp_thread::TurnProgress::RunningHook
                            )
                        ) {
                            Execution::Finalizing
                        } else {
                            Execution::Running
                        };
                    }
                });
            }
            send(updates, Update::Progress(progress)).await?;
        }
        let event = if is_codex {
            self.projection
                .as_mut()
                .context("Missing native projection")?
                .notification(&method, params)?
        } else if method == "event" {
            let turn = self.turn.as_mut().context("Missing turn")?;
            let event = sdk_event(params.clone(), &mut turn.media)?;
            if (self.claude || self.open_code)
                && let Some(projection) = self.projection.as_mut()
            {
                projection.sdk_event(event, params, false)
            } else {
                Some(event)
            }
        } else {
            None
        };
        if let Some(event) = event {
            send(updates, Update::Event(event)).await?;
        }
        if is_codex && method == "item/fileChange/patchUpdated" {
            self.refresh_patch_approval(&string(params, "itemId")?, updates)
                .await?;
        } else if is_codex && params["item"]["type"] == "fileChange" {
            self.refresh_patch_approval(&string(&params["item"], "id")?, updates)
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

#[derive(Debug, thiserror::Error)]
#[error("The native action requires a read-only session and a single text input")]
struct InvalidInput;

// A paused window must not block interrupts or request withdrawal. Keep a
// bounded overflow buffer and merge only adjacent chunks of the same item.
struct Outbox {
    sender: async_channel::Sender<Update>,
    queue: VecDeque<Update>,
}

impl Outbox {
    fn new(sender: async_channel::Sender<Update>) -> Self {
        Self {
            sender,
            queue: VecDeque::new(),
        }
    }
    fn flush(&mut self) -> Result<()> {
        while let Some(update) = self.queue.pop_front() {
            match self.sender.try_send(update) {
                Ok(()) => {}
                Err(async_channel::TrySendError::Full(update)) => {
                    self.queue.push_front(update);
                    break;
                }
                Err(async_channel::TrySendError::Closed(_)) => bail!("Native session was closed"),
            }
        }
        Ok(())
    }
}

async fn send(updates: &mut Outbox, update: Update) -> Result<()> {
    match (updates.queue.back_mut(), &update) {
        (
            Some(Update::Event(Event::Text {
                id: Some(left),
                text,
            })),
            Update::Event(Event::Text {
                id: Some(right),
                text: delta,
            }),
        )
        | (
            Some(Update::Event(Event::ToolDelta { id: left, text })),
            Update::Event(Event::ToolDelta {
                id: right,
                text: delta,
            }),
        ) if left == right && text.len() + delta.len() <= 65536 => {
            text.push_str(delta);
            return Ok(());
        }
        _ => {}
    }
    ensure!(
        updates.queue.len() < 512,
        "Native UI backlog exceeded its limit. Reopen to verify the turn."
    );
    updates.queue.push_back(update);
    updates.flush()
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
                let permit=match &update {Update::Ide(_,_,permit)=>Some(permit.clone()),_=>None};
                match update {
                    Update::Configuration(event)=>{
                        let rejected=matches!(event,ConfigurationEvent::Rejected);
                        config.observe(event);
                        if rejected {config.finish_open_code_turn();}
                        cx.notify();
                    }
                    Update::OpenCode(value)=>{config.observe_open_code(value);cx.notify();}
                    Update::Claude(value)=>{config.observe_claude(value);cx.notify();}
                    Update::Skills(commands)=>{config.replace_commands(commands);thread.update_available_commands(config.commands(),cx);}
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
                        config.clear_quota();
                        *config.plan.borrow_mut() = plan;
                        thread.update_reported_quota(None, cx);
                    }
                    Update::Quota(quota) => thread.update_reported_quota(Some(config.update_quota(*quota)), cx),
                    Update::Event(event) => event.apply(thread, cx)?,
                    Update::Ide(ticket,_,permit) if permit.code_request().is_some() => {
                        let commands=commands.clone();
                        cx.spawn(async move |thread,cx|{
                            let Some(thread)=thread.upgrade() else {return};
                            let answer=match crate::code::invoke(&thread,&permit,cx).await{
                                Ok(value)=>value,
                                Err(error)=>Value::String(error.to_string()),
                            };
                            if commands.send(Command::Answer{ticket,answer}).await.is_err(){
                                log::trace!("Code request owner ended");
                            }
                        }).detach();
                    }
                    Update::Ask(ticket, question) | Update::Ide(ticket,question,_) => {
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
                        cx.spawn(async move |thread, cx| {
                            let mut answer = answer.await;
                            let Some(trust) = trust.upgrade() else {
                                return;
                            };
                            if cx.update(|cx| trust.check(cx)).is_err() {
                                commands.close();
                                return;
                            }
                            if let Some(permit)=permit {
                                answer=if answer==true {
                                    thread.update(cx,|_,cx|permit.read(&trust,cx)).ok().and_then(Result::ok)
                                        .map(Value::from).unwrap_or(Value::Null)
                                }else{Value::Bool(false)};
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
                        config.finish_open_code_turn();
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
                    config.invalidate();
                    thread.update_reported_quota(None,cx);
                    thread.handle_connection_lost(cx);
                })
                .log_err();
        }
    })
}

#[cfg(test)]
mod code_policy_tests {
    use super::*;
    #[test]
    fn restricted_turns_cannot_run_host_tasks_or_recover_privilege_from_a_notification() {
        let workspace = CodePolicy::from_sandbox(&json!({"type":"workspaceWrite"}));
        let full = CodePolicy::from_sandbox(&json!({"type":"dangerFullAccess"}));
        let read = CodePolicy::from_sandbox(&json!({"type":"readOnly"}));
        for name in [
            "ssh.execute",
            "ssh.upload",
            "database.request_change",
            "browser.open",
            "browser.click",
        ] {
            let request = crate::code::Request {
                action: name.to_owned(),
                reference: None,
                value: None,
            };
            assert!(request.writes());
            assert!(
                !workspace.allows_mutation(&request, true) && !read.allows_mutation(&request, true)
            );
            assert!(full.allows_mutation(&request, true));
        }
        assert!(workspace < CodePolicy::Tasks && read < CodePolicy::Editor);
        assert_eq!(workspace.min(full), CodePolicy::Editor);
        assert_eq!(full.min(read).min(full), CodePolicy::ReadOnly);
        assert_eq!(CodePolicy::from_sandbox(&Value::Null), CodePolicy::ReadOnly);
    }
}
