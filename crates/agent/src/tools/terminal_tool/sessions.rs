use super::*;
use crate::{TerminalHandle, Thread, ToolPermissionDecision, decide_permission_from_settings};
use agent_settings::{AgentSettings, SandboxPermissions};
use gpui::WeakEntity;
use project::trusted_worktrees::TrustedWorktrees;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Weak,
};

const MAX_RUNNING: usize = 4;
const MAX_RETAINED: usize = 8;
const MAX_RUNTIME: Duration = Duration::from_secs(30 * 60);
const POLICY_CHECK_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const MAX_OUTPUT_BYTES: u64 = 32 * 1024;

#[derive(Clone, Default)]
pub(crate) struct TerminalSessions {
    owner: Option<WeakEntity<Thread>>,
    store: Rc<RefCell<SessionStore>>,
}

#[derive(Default)]
struct SessionStore {
    generation: u64,
    pending: usize,
    sessions: VecDeque<Rc<Session>>,
}

pub(super) struct Reservation(Rc<RefCell<SessionStore>>);

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.borrow_mut().pending -= 1;
    }
}

#[derive(Clone)]
pub(super) struct TerminalAccess {
    project: Entity<Project>,
    owner: Option<WeakEntity<Thread>>,
    store: Weak<RefCell<SessionStore>>,
    generation: u64,
    command: String,
    allowed: bool,
    sandboxed: bool,
    permissions: SandboxPermissions,
}

fn decision(input: &String, cx: &App) -> ToolPermissionDecision {
    decide_permission_from_settings(
        TerminalTool::NAME,
        std::slice::from_ref(input),
        AgentSettings::get_global(cx),
    )
}

impl TerminalAccess {
    pub(super) fn validate_launch(
        &self,
        events: &ToolCallEventStream,
        cx: &App,
    ) -> Result<(), String> {
        if events.was_cancelled_by_user()
            || self
                .store
                .upgrade()
                .is_none_or(|store| store.borrow().generation != self.generation)
        {
            return Err("Terminal launch was cancelled.".into());
        }
        self.validate(cx)
    }

    fn validate(&self, cx: &App) -> Result<(), String> {
        let project = self.project.read(cx);
        if TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
            || self.owner.as_ref().is_some_and(|thread| {
                thread
                    .upgrade()
                    .is_none_or(|thread| !thread.read(cx).terminal_enabled(self.sandboxed, cx))
            })
        {
            return Err("Terminal access is no longer available in this thread.".into());
        }
        let current = &AgentSettings::get_global(cx).sandbox_permissions;
        if self.sandboxed != sandboxing_enabled_for_project(project, cx)
            || (self.permissions.allow_fs_write_all && !current.allow_fs_write_all)
            || (self.permissions.allow_all_hosts && !current.allow_all_hosts)
            || self
                .permissions
                .network_hosts
                .iter()
                .any(|host| !current.network_hosts.contains(host))
            || self
                .permissions
                .write_paths
                .iter()
                .any(|path| !current.write_paths.contains(path))
        {
            return Err("Sandbox permissions changed. The terminal can no longer be used.".into());
        }
        match decision(&self.command, cx) {
            ToolPermissionDecision::Deny(reason) => Err(reason),
            ToolPermissionDecision::Confirm if self.allowed => {
                Err("Terminal permission was withdrawn.".into())
            }
            _ => Ok(()),
        }
    }
}

struct Session {
    id: String,
    access: TerminalAccess,
    state: RefCell<SessionState>,
    stop_reason: Cell<Option<&'static str>>,
    write_version: Cell<u64>,
    pending_line: RefCell<String>,
    sandbox_note: Option<String>,
    _monitor: Task<()>,
}

enum SessionState {
    Running(Rc<dyn TerminalHandle>),
    Finished(Result<ProcessOutput, String>),
}

impl Session {
    fn handle(&self) -> Option<Rc<dyn TerminalHandle>> {
        match &*self.state.borrow() {
            SessionState::Running(handle) => Some(handle.clone()),
            SessionState::Finished(_) => None,
        }
    }

    fn stop(&self, reason: &'static str, cx: &AsyncApp) -> Result<(), String> {
        if self.stop_reason.get().is_none()
            && let Some(handle) = self.handle()
        {
            handle.kill(cx).map_err(|error| error.to_string())?;
            self.stop_reason.set(Some(reason));
        }
        Ok(())
    }

    fn check(&self, cx: &AsyncApp) -> Result<(), String> {
        if let Err(error) = cx.update(|cx| self.access.validate(cx)) {
            self.stop("permission_revoked", cx)?;
            return Err(error);
        }
        Ok(())
    }

    fn snapshot(&self, cx: &AsyncApp) -> Result<String, String> {
        let mut output = match &*self.state.borrow() {
            SessionState::Running(handle) => handle
                .current_output(cx)
                .map_err(|error| error.to_string())?,
            SessionState::Finished(result) => result.clone()?,
        };
        let limit = cx.update(|cx| {
            AgentSettings::get_global(cx)
                .terminal_output_limit_bytes
                .min(MAX_OUTPUT_BYTES)
        }) as usize;
        if output.output.len() > limit {
            let start = output
                .output
                .ceil_char_boundary(output.output.len() - limit);
            output.output = output.output.split_off(start);
            output.truncated = true;
        }
        let status = if output.exit_status.is_some() {
            "exited"
        } else if self.stop_reason.get().is_some() {
            "stopping"
        } else {
            "running"
        };
        Ok(serde_json::json!({
            "terminal_id": self.id,
            "status": status,
            "stop_reason": self.stop_reason.get(),
            "exit_code": output.exit_status.as_ref().and_then(|status| status.exit_code),
            "signal": output.exit_status.as_ref().and_then(|status| status.signal.as_deref()),
            "output": output.output,
            "truncated": output.truncated,
            "write_version": self.write_version.get(),
            "sandbox_note": self.sandbox_note,
        })
        .to_string())
    }

    fn check_write(
        &self,
        input: &String,
        version: u64,
        events: &ToolCallEventStream,
        cx: &AsyncApp,
    ) -> Result<Rc<dyn TerminalHandle>, String> {
        self.check(cx)?;
        if events.was_cancelled_by_user() || self.stop_reason.get().is_some() {
            return Err("Terminal input cancelled.".into());
        }
        if self.write_version.get() != version {
            return Err(
                "Stale write_version. Read the latest output before deciding what to do.".into(),
            );
        }
        let pending = self.pending_line.borrow();
        let line = format!("{pending}{}", input.strip_suffix('\n').unwrap_or(input));
        if line.len() > 4096 {
            return Err("The pending line exceeds 4096 bytes.".into());
        }
        for text in [input, &line] {
            if let ToolPermissionDecision::Deny(reason) = cx.update(|cx| decision(text, cx)) {
                return Err(reason);
            }
        }
        let handle = self.handle().ok_or("Terminal already exited.")?;
        if handle
            .was_stopped_by_user(cx)
            .map_err(|error| error.to_string())?
            || handle
                .wait_for_exit(cx)
                .map_err(|error| error.to_string())?
                .now_or_never()
                .is_some()
        {
            return Err("Terminal already stopped.".into());
        }
        Ok(handle)
    }

    async fn write(
        &self,
        input: String,
        version: u64,
        events: &ToolCallEventStream,
        cx: &mut AsyncApp,
    ) -> Result<(), String> {
        if input.is_empty()
            || input.len() > 4096
            || input
                .strip_suffix('\n')
                .unwrap_or(&input)
                .chars()
                .any(char::is_control)
        {
            return Err("Write accepts one non-secret line of up to 4096 bytes, with an optional final newline.".into());
        }
        self.check_write(&input, version, events, cx)?;
        // A line accepted by a pending REPL has different semantics from the same
        // text in a shell. Never reuse command-pattern grants for interactive input.
        let approval = cx.update(|cx| {
            events.prompt_for_decision(
                Some(format!(
                    "Send input to {} ({})",
                    self.access.command, self.id
                )),
                Some(format!("Send exactly:\n```\n{input:?}\n```")),
                vec![
                    acp_v2::PermissionOption::new(
                        "send",
                        "Send once",
                        acp_v2::PermissionOptionKind::AllowOnce,
                    ),
                    acp_v2::PermissionOption::new(
                        "deny",
                        "Deny",
                        acp_v2::PermissionOptionKind::RejectOnce,
                    ),
                ],
                cx,
            )
        });
        if approval
            .await
            .map_err(|error| error.to_string())?
            .0
            .as_ref()
            != "send"
        {
            return Err("Terminal input denied.".into());
        }
        let handle = self.check_write(&input, version, events, cx)?;
        self.write_version
            .set(version.checked_add(1).ok_or("Input sequence exhausted.")?);
        handle
            .write_input(input.as_bytes().to_vec(), cx)
            .map_err(|error| error.to_string())?;
        if input.ends_with('\n') {
            self.pending_line.borrow_mut().clear();
        } else {
            self.pending_line.borrow_mut().push_str(&input);
        }
        Ok(())
    }
}

impl TerminalSessions {
    pub(crate) fn new(owner: WeakEntity<Thread>) -> Self {
        Self {
            owner: Some(owner),
            ..Default::default()
        }
    }

    pub(crate) fn has_running(&self) -> bool {
        let store = self.store.borrow();
        store.pending > 0
            || store
                .sessions
                .iter()
                .any(|session| session.handle().is_some())
    }

    pub(crate) fn stop_all(&self, cx: &mut App) {
        let mut store = self.store.borrow_mut();
        store.generation = store.generation.wrapping_add(1);
        for session in &store.sessions {
            if session.stop_reason.get().is_none()
                && let Some(handle) = session.handle()
            {
                session.stop_reason.set(Some("cancelled"));
                cx.spawn(async move |cx| {
                    if let Err(error) = handle.kill(cx) {
                        log::error!("Failed to stop terminal: {error}");
                    }
                })
                .detach();
            }
        }
    }

    pub(super) fn reserve(&self) -> Result<Reservation, String> {
        let mut store = self.store.borrow_mut();
        let running = store
            .sessions
            .iter()
            .filter(|session| session.handle().is_some())
            .count();
        if running + store.pending >= MAX_RUNNING {
            return Err(
                "At most 4 interactive terminals may run per thread. Stop an unused task first."
                    .into(),
            );
        }
        store.pending += 1;
        Ok(Reservation(self.store.clone()))
    }

    pub(super) fn access(
        &self,
        project: &Entity<Project>,
        input: &TerminalToolRequest,
        cx: &App,
    ) -> Result<TerminalAccess, String> {
        let sandboxed = sandboxing_enabled_for_project(project.read(cx), cx);
        if input.session.action == TerminalAction::Start
            && self
                .owner
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_some_and(|thread| thread.read(cx).is_subagent())
        {
            return Err("Subagents may only run foreground commands.".into());
        }
        if (self.owner.is_some() || input.session.action == TerminalAction::Start)
            && sandboxed != input.sandbox.is_some()
        {
            return Err(
                "The terminal sandbox mode has changed. Request the current tool schema.".into(),
            );
        }
        let access = TerminalAccess {
            project: project.clone(),
            owner: self.owner.clone(),
            store: Rc::downgrade(&self.store),
            generation: self.store.borrow().generation,
            command: input.command.clone(),
            allowed: decision(&input.command, cx) == ToolPermissionDecision::Allow,
            sandboxed,
            permissions: AgentSettings::get_global(cx).sandbox_permissions.clone(),
        };
        access.validate(cx)?;
        Ok(access)
    }

    pub(super) fn start(
        &self,
        handle: Rc<dyn TerminalHandle>,
        access: TerminalAccess,
        timeout: Option<Duration>,
        sandbox_note: Option<String>,
        cx: &mut AsyncApp,
    ) -> Result<String, String> {
        let wait = handle
            .wait_for_exit(cx)
            .map_err(|error| error.to_string())?;
        let timeout = cx
            .background_executor()
            .timer(timeout.unwrap_or(MAX_RUNTIME).min(MAX_RUNTIME));
        let session = Rc::new_cyclic(|session: &Weak<Session>| {
            let weak = session.clone();
            let monitor = cx.spawn(async move |cx| {
                let mut wait = wait.fuse();
                let mut timeout = timeout.fuse();
                loop {
                    futures::select_biased! {
                        status = wait => {
                            if let Some(session) = weak.upgrade()
                                && let Some(handle) = session.handle()
                            {
                                let output = handle.current_output(cx).map(|output| output.exit_status(status)).map_err(|error| error.to_string());
                                if handle.was_stopped_by_user(cx).unwrap_or(false) {
                                    session.stop_reason.set(Some("user_stopped"));
                                }
                                *session.state.borrow_mut() = SessionState::Finished(output);
                            }
                            return;
                        }
                        _ = timeout => {
                            let Some(session) = weak.upgrade() else { return };
                            if let Err(error) = session.stop("timed_out", cx) {
                                log::error!("Terminal timeout failed: {error}");
                            }
                        }
                        _ = cx.background_executor().timer(POLICY_CHECK_INTERVAL).fuse() => {
                            let Some(session) = weak.upgrade() else { return };
                            if session.stop_reason.get().is_none() && session.check(cx).is_err() {
                                log::warn!("Terminal access revoked");
                            }
                        }
                    }
                }
            });
            Session {
                id: uuid::Uuid::new_v4().to_string(),
                access,
                state: RefCell::new(SessionState::Running(handle)),
                stop_reason: Cell::new(None),
                write_version: Cell::new(0),
                pending_line: RefCell::default(),
                sandbox_note,
                _monitor: monitor,
            }
        });
        let snapshot = session.snapshot(cx).inspect_err(|_| {
            if let Err(error) = session.stop("output_error", cx) {
                log::error!("Terminal cleanup failed: {error}");
            }
        })?;
        let mut store = self.store.borrow_mut();
        if store.sessions.len() >= MAX_RETAINED
            && let Some(index) = store
                .sessions
                .iter()
                .position(|session| session.handle().is_none())
        {
            store.sessions.remove(index);
        }
        store.sessions.push_back(session);
        Ok(snapshot)
    }

    pub(super) async fn control(
        &self,
        request: TerminalToolRequest,
        events: ToolCallEventStream,
        cx: &mut AsyncApp,
    ) -> Result<String, String> {
        if !request.command.is_empty()
            || !request.cd.is_empty()
            || request.timeout_ms.is_some()
            || request.selection.is_enabled()
            || request
                .sandbox
                .as_ref()
                .is_some_and(|sandbox| *sandbox != TerminalSandboxInput::default())
        {
            return Err(
                "An existing terminal cannot change its command, directory, timeout or sandbox."
                    .into(),
            );
        }
        let input = request.session;
        let id = input
            .terminal_id
            .as_deref()
            .ok_or("Specify a terminal_id from start.")?;
        let session = self
            .store
            .borrow()
            .sessions
            .iter()
            .find(|session| session.id == id)
            .cloned()
            .ok_or("Unknown or expired terminal in this thread.")?;
        session.check(cx)?;
        match (input.action, input.input, input.write_version) {
            (TerminalAction::Read, None, None) => {}
            (TerminalAction::Stop, None, None) => session.stop("stopped", cx)?,
            (TerminalAction::Write, Some(input), Some(version)) => {
                session.write(input, version, &events, cx).await?
            }
            _ => return Err("Only write accepts and requires input and write_version.".into()),
        }
        session.snapshot(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{FakeTerminalHandle, FakeThreadEnvironment, init_test};
    use gpui::TestAppContext;
    use serde_json::{Value, json};

    async fn fake_tool(cx: &mut TestAppContext) -> (Arc<TerminalTool>, Rc<FakeThreadEnvironment>) {
        init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let environment = Rc::new(cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            settings.tool_permissions.tools.remove(TerminalTool::NAME);
            settings.sandbox_permissions.allow_unsandboxed = true;
            settings.terminal_output_limit_bytes = 5;
            AgentSettings::override_global(settings, cx);
            FakeThreadEnvironment::default().with_terminal(
                FakeTerminalHandle::new_never_exits(cx)
                    .with_output(ProcessOutput::new("prefix 中🙂", false)),
            )
        }));
        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(TerminalTool::new(project, environment.clone()));
        (tool, environment)
    }

    async fn call<T: AgentTool<Output = String>>(
        tool: &Arc<T>,
        input: Value,
        cx: &mut TestAppContext,
    ) -> Result<Value, String> {
        let (stream, _events) = ToolCallEventStream::test();
        let input = ToolInput::ready(input);
        let reply = cx.update(|cx| tool.clone().run(input, stream, cx)).await?;
        serde_json::from_str(&reply).map_err(|error| format!("{error}: {reply}"))
    }

    #[gpui::test]
    async fn test_terminal_session_ownership_stop_and_tail(cx: &mut TestAppContext) {
        let (tool, environment) = fake_tool(cx).await;
        let started = call(
            &tool,
            json!({"action": "start", "command": "cat", "cd": "root"}),
            cx,
        )
        .await
        .expect("start");
        let id = &started["terminal_id"];
        assert!(id.is_string());
        assert_eq!(started["status"], "running");
        assert_eq!(started["output"], "🙂");
        assert_eq!(started["truncated"], true);
        assert_eq!(environment.terminal_output_limits(), vec![Some(5)]);
        assert!(tool.sessions.has_running());

        #[allow(clippy::arc_with_non_send_sync)]
        let foreign = Arc::new(TerminalTool::new(tool.project.clone(), environment.clone()));
        for action in ["read", "stop", "write"] {
            let error = call(&foreign, json!({"action":action,"terminal_id":id}), cx)
                .await
                .expect_err("foreign session");
            assert!(error.contains("Unknown or expired"));
        }
        let read = json!({"action":"read", "terminal_id":id});
        assert_eq!(
            call(&tool, read.clone(), cx).await.expect("read")["status"],
            "running"
        );
        assert!(
            call(
                &tool,
                json!({"action":"write","terminal_id":id,"write_version":1,"input":"stale"}),
                cx
            )
            .await
            .expect_err("stale input")
            .contains("Stale")
        );
        assert!(call(&tool, json!({"action":"write","terminal_id":id,"write_version":0,"input":"line\nanother"}), cx).await.is_err());
        call(&tool, json!({"action":"stop","terminal_id":id}), cx)
            .await
            .expect("stop");
        cx.run_until_parked();
        let finished = call(&tool, read, cx).await.expect("exit status");
        assert_eq!(finished["status"], "exited");
        assert_eq!(finished["stop_reason"], "stopped");
        assert!(!tool.sessions.has_running());
        assert_eq!(environment.terminal_creation_count(), 1);
    }

    #[gpui::test]
    async fn test_terminal_session_input_rechecks_permissions_and_cancellation(
        cx: &mut TestAppContext,
    ) {
        let (tool, _) = fake_tool(cx).await;
        let started = call(
            &tool,
            json!({"action":"start","command":"cat","cd":"root"}),
            cx,
        )
        .await
        .expect("start");
        let id = &started["terminal_id"];
        let session = tool
            .sessions
            .store
            .borrow()
            .sessions
            .front()
            .cloned()
            .expect("session");
        let write = |input: &str| json!({"action":"write", "input":input,"terminal_id":id,"write_version":0});
        session.pending_line.borrow_mut().push_str("rm -");
        assert!(call(&tool, write("rf /\n"), cx).await.is_err());
        session.pending_line.borrow_mut().clear();
        let (stream, mut events, mut cancellation) = ToolCallEventStream::test_with_cancellation();
        let task = cx.update(|cx| {
            tool.clone()
                .run(ToolInput::ready(write("ok\n")), stream, cx)
        });
        let approval = events.expect_authorization().await;
        ToolCallEventStream::signal_cancellation_with_sender(&mut cancellation);
        approval
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("send"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .expect("late write approval");
        assert!(
            task.await
                .expect_err("cancelled approval")
                .contains("cancelled")
        );
        assert_eq!(session.write_version.get(), 0);
        cx.update(|cx| tool.sessions.stop_all(cx));
        cx.run_until_parked();
        assert!(!tool.sessions.has_running());
        assert_eq!(session.stop_reason.get(), Some("cancelled"));
    }

    #[gpui::test]
    async fn test_terminal_session_timeout_and_limit(cx: &mut TestAppContext) {
        let (tool, environment) = fake_tool(cx).await;
        let reservations = (0..MAX_RUNNING - 1)
            .map(|_| tool.sessions.reserve().expect("slot"))
            .collect::<Vec<_>>();
        let start = json!({"action":"start","command":"cat","cd":"root","timeout_ms": u64::MAX});
        let started = call(&tool, start.clone(), cx).await.expect("start");
        assert!(
            call(&tool, start, cx)
                .await
                .expect_err("limit")
                .contains("At most")
        );
        assert_eq!(environment.terminal_creation_count(), 1);
        drop(reservations);
        cx.executor().advance_clock(MAX_RUNTIME);
        cx.run_until_parked();
        let status = call(
            &tool,
            json!({"action":"read","terminal_id":started["terminal_id"]}),
            cx,
        )
        .await
        .expect("read");
        assert_eq!(status["stop_reason"], "timed_out");
        assert_eq!(status["status"], "exited");
        assert!(!tool.sessions.has_running());
    }

    #[gpui::test]
    async fn test_terminal_session_revocation_stops_without_polling(cx: &mut TestAppContext) {
        let (tool, _) = fake_tool(cx).await;
        let started = call(
            &tool,
            json!({"action":"start","command":"cat","cd":"root"}),
            cx,
        )
        .await
        .expect("start");
        cx.run_until_parked();
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Deny;
            AgentSettings::override_global(settings, cx);
        });
        cx.executor().advance_clock(POLICY_CHECK_INTERVAL);
        cx.run_until_parked();
        assert!(!tool.sessions.has_running());
        assert!(
            call(
                &tool,
                json!({"action":"read","terminal_id":started["terminal_id"]}),
                cx
            )
            .await
            .is_err()
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn test_terminal_session_native_sandboxed_pty_write_and_exit(cx: &mut TestAppContext) {
        use crate::{
            NativeAgent, NativeAgentConnection, NativeThreadEnvironment, Templates, ThreadStore,
        };
        use acp_thread::AgentConnection as _;
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::AppContext as _;
        use util::path_list::PathList;

        init_test(cx);
        cx.executor().allow_parking();
        cx.update(|cx| {
            cx.update_flags(true, vec!["sandboxing".into()]);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            settings.tool_permissions.tools.remove(TerminalTool::NAME);
            settings.sandbox_permissions = SandboxPermissions::default();
            AgentSettings::override_global(settings, cx);
        });
        let directory = tempfile::tempdir().expect("test directory");
        let fs = fs::RealFs::new(None, cx.executor());
        let project = Project::test(fs.clone(), [directory.path()], cx).await;
        let store = cx.new(ThreadStore::new);
        let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[directory.path()]),
                    cx,
                )
            })
            .await
            .expect("native session");
        let thread = cx.update(|cx| {
            connection
                .thread(acp_thread.read(cx).session_id(), cx)
                .expect("thread")
        });
        let environment = Rc::new(NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: thread.downgrade(),
            acp_thread: acp_thread.downgrade(),
        });
        let mut tool = SandboxedTerminalTool::new(project, environment);
        tool.sessions = TerminalSessions::new(thread.downgrade());
        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(tool);
        let started = call(
            &tool,
            json!({
                "action":"start",
                "command":"read -r -t 10 answer && printf 'input-received\\n'",
                "cd":directory.path()
            }),
            cx,
        )
        .await
        .expect("interactive process");
        let handle = tool
            .sessions
            .store
            .borrow()
            .sessions
            .front()
            .and_then(|session| session.handle())
            .expect("live terminal");
        let async_cx = cx.update(|cx| cx.to_async());
        let wait = handle.wait_for_exit(&async_cx).expect("wait");
        drop(handle);
        let id = &started["terminal_id"];
        let request =
            json!({"action":"write","terminal_id":id,"input":"test-input\n","write_version":0});
        let (stream, mut events) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.clone()
                .run(ToolInput::ready(request.clone()), stream, cx)
        });
        let approval = events.expect_authorization().await;
        approval
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("send"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .expect("approve once");
        let written: Value = serde_json::from_str(&task.await.expect("write")).expect("snapshot");
        assert_eq!(written["write_version"], 1);
        assert!(
            call(&tool, request, cx)
                .await
                .expect_err("replayed write")
                .contains("Stale")
        );
        assert_eq!(wait.await.exit_code, Some(0));
        cx.run_until_parked();
        let result = call(&tool, json!({"action":"read","terminal_id":id}), cx)
            .await
            .expect("exit status");
        assert_eq!(result["status"], "exited");
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["output"]
                .as_str()
                .is_some_and(|output| output.contains("input-received"))
        );
    }
}
