mod auth;
pub(crate) mod catalog;
mod codex;
pub(crate) mod diagnostics;
mod domain;
mod events;
pub(crate) mod ide;
mod interaction;
pub(crate) mod launch;
mod media;
pub mod operations;
pub(crate) mod permissions;
mod runtime;
pub(crate) mod status;
mod wire;

use crate::{AgentServer, AgentServerDelegate};
use acp_thread::{
    AcpThread, AgentConnection, AgentSessionConfigOptions, PredictionMode, PromptSample,
    SubmissionId,
};
use action_log::ActionLog;
use agent_client_protocol::{v1::schema as v1, v2::schema as acp};
use anyhow::{Context as _, Result, anyhow, ensure};
use collections::{HashMap, HashSet};
use domain::{Config, Input, SessionInfo};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, Entity, SharedString, Subscription, Task, WeakEntity};
use project::{AgentId, Project};
use runtime::Command;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    any::Any,
    cell::{Cell, RefCell},
    rc::Rc,
};
use util::path_list::PathList;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NativeProvider {
    Codex,
    Claude,
    OpenCode,
}

impl NativeProvider {
    pub const ALL: [Self; 3] = [Self::Codex, Self::Claude, Self::OpenCode];

    pub fn id(self) -> AgentId {
        AgentId::new(match self {
            Self::Codex => "luma.native.codex",
            Self::Claude => "luma.native.claude",
            Self::OpenCode => "luma.native.opencode",
        })
    }

    pub fn from_id(id: &AgentId) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == *id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex · App Server",
            Self::Claude => "Claude Code · SDK",
            Self::OpenCode => "OpenCode · Server",
        }
    }

    fn session_key(self, id: &str) -> Result<acp::SessionId> {
        ensure!(
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "Invalid native session identifier"
        );
        Ok(acp::SessionId::new(format!("{}:1:{id}", self.id())))
    }

    fn decode(self, key: &acp::SessionId) -> Result<String> {
        let id = key
            .0
            .strip_prefix(&format!("{}:1:", self.id()))
            .context("Session belongs to a different runtime")?;
        self.session_key(id)?;
        Ok(id.to_owned())
    }
}

impl AgentServer for NativeProvider {
    fn logo(&self) -> ui::IconName {
        match self {
            Self::Codex => ui::IconName::AiCodex,
            Self::Claude => ui::IconName::AiClaude,
            Self::OpenCode => ui::IconName::AiOpenCode,
        }
    }
    fn agent_id(&self) -> AgentId {
        self.id()
    }
    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }

    fn connect(
        &self,
        _: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>> {
        if !project.read(cx).is_local() || project.read(cx).is_shared() {
            return Task::ready(Err(anyhow!(
                "Native agents require a local, unshared project"
            )));
        }
        Task::ready(Ok(Rc::new(Connection {
            provider: *self,
            auth: if *self == Self::Codex {
                auth::methods()
            } else {
                Vec::new()
            },
            project: project.downgrade(),
            sessions: RefCell::default(),
            opening: Rc::default(),
            closed: Cell::new(false),
        })))
    }
}

struct Connection {
    provider: NativeProvider,
    project: WeakEntity<Project>,
    auth: Vec<acp::AuthMethod>,
    sessions: RefCell<HashMap<acp::SessionId, Session>>,
    opening: Rc<RefCell<HashSet<acp::SessionId>>>,
    closed: Cell<bool>,
}

struct Session {
    authority: ide::Authority,
    facts: Option<crate::session::Reader>,
    submission: Cell<u64>,
    thread: WeakEntity<AcpThread>,
    config: Rc<Config>,
    commands: async_channel::Sender<Command>,
    trust: Rc<launch::Trust>,
    journal: domain::Journal,
    pump: Task<()>,
    _release: Subscription,
    _prediction_settings: Option<Subscription>,
    _activity: Entity<status::SessionActivity>,
}

impl Session {
    fn check(&self, cx: &mut App) -> Result<()> {
        self.trust.check(cx)?;
        ensure!(
            !self.commands.is_closed(),
            "Native runtime disconnected. Reopen this thread to resume."
        );
        Ok(())
    }
}

impl Connection {
    fn open(
        self: Rc<Self>,
        project: Entity<Project>,
        dirs: PathList,
        key: Option<acp::SessionId>,
        title: Option<SharedString>,
        cx: &mut App,
    ) -> Task<Result<Entity<AcpThread>>> {
        let provider = self.provider;
        let version = release_channel::AppVersion::global(cx).to_string();
        cx.spawn(async move |cx| {
            ensure!(
                !self.closed.get() && self.project == project.downgrade(),
                "Native project is no longer available"
            );
            let original = key.as_ref().map(|id| provider.decode(id)).transpose()?;
            let _opening = if let Some(id) = key.as_ref() {
                ensure!(
                    !self.sessions.borrow().contains_key(id)
                        && self.opening.borrow_mut().insert(id.clone()),
                    "Native session is already open"
                );
                let opening = self.opening.clone();
                let id = id.clone();
                Some(util::defer(move || {
                    opening.borrow_mut().remove(&id);
                }))
            } else {
                None
            };
            let trust = cx.update(|cx| launch::Trust::new(&project, &dirs, cx))?;
            let connecting = cx.update(|cx| status::SessionActivity::connecting(provider, cx));
            let (driver, mut info) =
                launch::open(provider, &project, &trust, original, false, version, cx)
                    .await
                    .inspect_err(|error| {
                        cx.update(|cx| status::NativeRuntimeActivity::failed(provider, error, cx))
                    })?;
            drop(connecting);
            let id = provider.session_key(&info.session_id)?;
            ensure!(
                key.is_none_or(|key| key == id) && !self.sessions.borrow().contains_key(&id),
                "Mismatched or duplicate native session"
            );
            let mut history = std::mem::take(&mut info.history).into_iter();
            let thread = cx.update(|cx| {
                ensure!(!self.closed.get(), "Native connection closed");
                trust.check(cx)?;
                self.attach(project, dirs, title, id.clone(), trust, driver, info, cx)
            })?;
            // Reconstruct long provider histories in batches so other projects can still render.
            while history.len() > 0 {
                thread.update(cx, |thread, cx| -> Result<()> {
                    for event in history.by_ref().take(64) {
                        event.apply(thread, cx)?;
                    }
                    Ok(())
                })?;
                smol::future::yield_now().await;
            }
            cx.update(|cx| {
                self.sessions
                    .borrow()
                    .get(&id)
                    .context("Session closed during replay")?
                    .check(cx)
            })?;
            Ok(thread)
        })
    }

    fn attach(
        self: &Rc<Self>,
        project: Entity<Project>,
        dirs: PathList,
        title: Option<SharedString>,
        id: acp::SessionId,
        trust: launch::Trust,
        mut driver: runtime::Driver,
        info: SessionInfo,
        cx: &mut App,
    ) -> Result<Entity<AcpThread>> {
        driver.bind_host(
            project.entity_id().as_u64(),
            trust.project_root(cx)?.entity_id().as_u64(),
        );
        let trust = Rc::new(trust);
        let config = Rc::new(Config::new(self.provider, info));
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let thread = cx.new(|cx| {
            AcpThread::new(
                None,
                title,
                Some(dirs),
                self.clone(),
                project,
                action_log,
                id.clone(),
                config.prompt_capabilities(),
                cx,
            )
        });
        let available = config.commands();
        if !available.is_empty() {
            thread.update(cx, |thread, cx| {
                thread.update_available_commands(available, cx)
            });
        }
        let (commands, receiver) = async_channel::bounded(64);
        let (updates, incoming) = async_channel::bounded(128);
        let revoked = trust.revoked.clone();
        let journal = driver.journal.clone();
        let authority = driver.authority.clone();
        let facts = driver.reader();
        let closing = commands.clone();
        let worker = cx.background_spawn(async move {
            smol::future::or(
                async move {
                    revoked.recv().await.ok();
                    Err(anyhow!("Project access was revoked"))
                },
                driver.run(receiver, updates, closing.closed()),
            )
            .await
        });
        let weak = thread.downgrade();
        let pump = runtime::pump(
            weak.clone(),
            commands.clone(),
            incoming,
            worker,
            Rc::downgrade(&trust),
            config.clone(),
            cx,
        );
        let connection = Rc::downgrade(self);
        let prediction_settings = (self.provider == NativeProvider::Claude
            && config.supports("promptSuggestions"))
        .then(|| {
            let commands = commands.clone();
            let mut enabled = true;
            cx.observe_global::<settings::SettingsStore>(move |cx| {
                let requested =
                    acp_thread::prompt_suggestions_enabled(&NativeProvider::Claude.id().0, cx);
                if enabled && !requested && commands.try_send(Command::DisableSuggestions).is_err()
                {
                    log::trace!("Native session unavailable for prediction setting update");
                }
                enabled = requested;
            })
        });
        let release = cx.observe_release(&thread, {
            let id = id.clone();
            let weak = weak.clone();
            move |_, _| {
                if let Some(connection) = connection.upgrade() {
                    connection
                        .sessions
                        .borrow_mut()
                        .retain(|key, session| key != &id || session.thread != weak);
                }
            }
        });
        self.sessions.borrow_mut().insert(
            id,
            Session {
                authority,
                facts,
                submission: Cell::new(0),
                thread: weak,
                _activity: status::SessionActivity::connected(self.provider, commands.clone(), cx),
                commands,
                config,
                trust,
                journal,
                pump,
                _release: release,
                _prediction_settings: prediction_settings,
            },
        );
        Ok(thread)
    }

    fn submit(
        &self,
        params: acp::PromptRequest,
        steer: bool,
        prediction: Option<SubmissionId>,
        cx: &mut App,
    ) -> Result<oneshot::Receiver<Result<v1::StopReason>>> {
        let sessions = self.sessions.borrow();
        let session = sessions
            .get(&params.session_id)
            .context("Unknown native session")?;
        session.check(cx)?;
        let mut input = Input::from_blocks(&params.prompt, &session.config)?;
        session.config.prediction_submission.set(prediction);
        if self.provider == NativeProvider::Claude && session.config.supports("promptSuggestions") {
            input.prompt_suggestions = Some(
                prediction.is_some()
                    && !steer
                    && input.plain_prompt
                    && acp_thread::prompt_suggestions_enabled(&self.provider.id().0, cx),
            );
        }
        let (reply, response) = oneshot::channel();
        let submission = if steer {
            session.submission.get()
        } else {
            session
                .submission
                .get()
                .checked_add(1)
                .context("Submission limit reached")?
        };
        let configure = !steer
            && self.provider == NativeProvider::Codex
            && !input
                .content
                .first()
                .and_then(|block| block["text"].as_str())
                .is_some_and(|text| matches!(text.trim(), "/compact" | "/review"));
        let command = if steer {
            ensure!(
                self.provider != NativeProvider::Codex
                    || !matches!(params.prompt.first(), Some(acp::ContentBlock::Text(first)) if first.text.trim()=="/compact"),
                "Wait for the current turn to finish before compacting"
            );
            ensure!(
                session.config.can_steer(),
                "Steering is unavailable for this runtime"
            );
            Command::Steer {
                submission,
                input,
                content: params.prompt,
                reply,
            }
        } else {
            Command::Prompt {
                submission,
                input,
                reply,
            }
        };
        session
            .commands
            .try_send(command)
            .map_err(|_| anyhow!("Native runtime is busy or disconnected"))?;
        session.submission.set(submission);
        if configure || (!steer && self.provider == NativeProvider::Claude) {
            session.config.requested();
        }
        Ok(response)
    }
}

impl AgentConnection for Connection {
    fn prediction_mode(&self, id: &acp::SessionId) -> PredictionMode {
        let sessions = self.sessions.borrow();
        let Some(session) = sessions
            .get(id)
            .filter(|session| !session.commands.is_closed())
        else {
            return PredictionMode::Unsupported;
        };
        match self.provider {
            NativeProvider::Codex if session.config.supports("thread/sample") => {
                PredictionMode::Codex
            }
            NativeProvider::Claude => PredictionMode::Claude,
            NativeProvider::Codex | NativeProvider::OpenCode => PredictionMode::Unsupported,
        }
    }

    fn sample_prompt(
        &self,
        id: &acp::SessionId,
        submission: SubmissionId,
        prompt: String,
        effort: String,
        cx: &mut App,
    ) -> Task<Option<PromptSample>> {
        if self.prediction_mode(id) != PredictionMode::Codex
            || !acp_thread::prompt_suggestions_enabled(&self.provider.id().0, cx)
        {
            return Task::ready(None);
        }
        let sessions = self.sessions.borrow();
        let Some(session) = sessions.get(id) else {
            return Task::ready(None);
        };
        if session.config.prediction_submission.get() != Some(submission)
            || session.check(cx).is_err()
        {
            return Task::ready(None);
        }
        session.config.prediction_submission.set(None);
        let (reply, response) = oneshot::channel();
        if session
            .commands
            .try_send(Command::Sample {
                prompt,
                effort,
                reply,
            })
            .is_err()
        {
            return Task::ready(None);
        }
        cx.spawn(async move |_| response.await.ok())
    }

    fn agent_id(&self) -> AgentId {
        self.provider.id()
    }
    fn agent_display_name(&self) -> Option<&str> {
        Some(self.provider.label())
    }
    fn telemetry_id(&self) -> SharedString {
        self.provider.id().0
    }
    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
    fn auth_methods(&self) -> &[acp::AuthMethod] {
        &self.auth
    }
    fn authenticate(&self, method: acp::AuthMethodId, cx: &mut App) -> Task<Result<()>> {
        if !self.closed.get() && self.provider == NativeProvider::Codex {
            return launch::login(self.project.clone(), method, cx);
        }
        Task::ready(Err(anyhow!("Use the provider's native authentication")))
    }

    fn supports_logout(&self) -> bool {
        !self.closed.get() && self.provider == NativeProvider::Codex
    }

    fn logout(&self, cx: &mut App) -> Task<Result<()>> {
        if self.supports_logout() {
            return launch::logout(self.project.clone(), cx);
        }
        Task::ready(Err(anyhow!("No active Codex connection")))
    }

    fn shutdown(&self) {
        self.closed.set(true);
        self.sessions.borrow_mut().clear();
    }
    fn supports_load_session(&self) -> bool {
        true
    }
    fn supports_close_session(&self) -> bool {
        true
    }
    fn supports_fork_session(&self) -> bool {
        true
    }
    fn supports_session_fork(&self, id: &acp::SessionId) -> bool {
        self.sessions
            .borrow()
            .get(id)
            .is_some_and(|session| session.config.supports("fork"))
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        dirs: PathList,
        cx: &mut App,
    ) -> Task<Result<Entity<AcpThread>>> {
        self.open(project, dirs, None, None, cx)
    }
    fn load_session(
        self: Rc<Self>,
        id: acp::SessionId,
        project: Entity<Project>,
        dirs: PathList,
        title: Option<SharedString>,
        cx: &mut App,
    ) -> Task<Result<Entity<AcpThread>>> {
        self.open(project, dirs, Some(id), title, cx)
    }
    fn close_session(self: Rc<Self>, id: &acp::SessionId, cx: &mut App) -> Task<Result<()>> {
        let Some(session) = self.sessions.borrow_mut().remove(id) else {
            return Task::ready(Ok(()));
        };
        // Keep trust observation alive while the provider flushes its own history.
        // Revocation still drops the worker immediately, even during a graceful close.
        session.authority.revoke();
        session.commands.close();
        let opening = self.opening.clone();
        let id = id.clone();
        opening.borrow_mut().insert(id.clone());
        let closing = util::defer(move || {
            opening.borrow_mut().remove(&id);
        });
        cx.spawn(async move |_| {
            let _closing = closing;
            session.pump.await;
            drop(session.trust);
            Ok(())
        })
    }
    fn fork_session(
        &self,
        id: acp::SessionId,
        cursor: Option<acp::CursorId>,
        project: Entity<Project>,
        dirs: PathList,
        cx: &mut App,
    ) -> Task<Result<acp::SessionId>> {
        let provider = self.provider;
        let version = release_channel::AppVersion::global(cx).to_string();
        if self.closed.get()
            || self.project != project.downgrade()
            || cursor.is_some()
            || !self.supports_session_fork(&id)
        {
            return Task::ready(Err(anyhow!(
                "Native forks require the current project and a full session"
            )));
        }
        cx.spawn(async move |cx| {
            let original = provider.decode(&id)?;
            let trust = cx.update(|cx| launch::Trust::new(&project, &dirs, cx))?;
            let (driver, info) = launch::open(
                provider,
                &project,
                &trust,
                Some(original),
                true,
                version,
                cx,
            )
            .await?;
            cx.background_spawn(driver.shutdown()).await;
            cx.update(|cx| trust.check(cx))?;
            let fork = provider.session_key(&info.session_id)?;
            ensure!(fork != id, "Provider did not create a new session");
            Ok(fork)
        })
    }
    fn validate_session_prompt(
        &self,
        id: &acp::SessionId,
        content: &[acp::ContentBlock],
    ) -> Result<()> {
        let sessions = self.sessions.borrow();
        let session = sessions.get(id).context("Unknown native session")?;
        Input::validate(content, &session.config)
    }
    fn prompt(&self, params: acp::PromptRequest, cx: &mut App) -> Task<Result<v1::PromptResponse>> {
        self.prompt_with_prediction(params, None, cx)
    }

    fn prompt_with_prediction(
        &self,
        params: acp::PromptRequest,
        submission: Option<SubmissionId>,
        cx: &mut App,
    ) -> Task<Result<v1::PromptResponse>> {
        let response = self.submit(params, false, submission, cx);
        cx.spawn(async move |_| {
            let stop = response?
                .await
                .context("Native runtime disconnected. Reopen this thread to resume.")??;
            Ok(v1::PromptResponse::new(stop))
        })
    }
    fn supports_steering(&self, id: &acp::SessionId) -> bool {
        self.sessions
            .borrow()
            .get(id)
            .is_some_and(|session| session.config.can_steer())
    }
    fn steer(&self, params: acp::PromptRequest, cx: &mut App) -> Task<Result<()>> {
        let response = self.submit(params, true, None, cx);
        cx.spawn(async move |_| {
            response?
                .await
                .context("Native steering was not acknowledged")??;
            Ok(())
        })
    }
    fn waits_for_interrupt_completion(&self) -> bool {
        true
    }
    fn cancel(&self, id: &acp::SessionId, _: &mut App) -> Result<()> {
        let sessions = self.sessions.borrow();
        let session = sessions.get(id).context("Unknown native session")?;
        session
            .commands
            .try_send(Command::Interrupt(session.submission.get()))
            .map_err(|_| anyhow!("Failed to interrupt native runtime"))
    }
    fn session_config_options(
        &self,
        id: &acp::SessionId,
        _: &App,
    ) -> Option<Rc<dyn AgentSessionConfigOptions>> {
        Some(self.sessions.borrow().get(id)?.config.clone())
    }
    fn recent_runtime_events(&self, id: &acp::SessionId) -> Vec<acp_thread::RuntimeEvent> {
        self.sessions
            .borrow()
            .get(id)
            .map(|session| session.journal.snapshot())
            .unwrap_or_default()
    }
    fn runtime_summary(&self, id: &acp::SessionId) -> Option<SharedString> {
        Some(self.sessions.borrow().get(id)?.config.summary())
    }
}

#[cfg(test)]
mod tests;
