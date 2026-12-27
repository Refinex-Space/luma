use super::{Authority, Identity, Trust, allowed};
use acp_thread::{AcpThread, AcpThreadEvent, PermissionRequestId, ThreadStatus};
use agent_client_protocol::{v1::schema as v1, v2::schema as v2};
use anyhow::{Context as _, Result, ensure};
use futures::{AsyncReadExt as _, AsyncWriteExt as _};
use gpui::{App, AsyncApp, Entity, Subscription, WeakEntity};
use project::Project;
use serde_json::Value;
use settings::SettingsStore;
use smol::net::{TcpListener, TcpStream};
use std::{
    cell::{Cell, OnceCell, RefCell},
    net::Ipv4Addr,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::atomic::Ordering,
    time::Duration,
};
use util::{ResultExt as _, path_list::PathList};
use uuid::Uuid;

const PAIR: &str = "LUMA_ACP_PAIR";
const RELAY: &str = "--luma-acp-stdio";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcpIdeStatus {
    NotDiscovered,
    Discovered,
    UnverifiedSource,
    AwaitingApproval,
    Revoked,
    Disconnected,
    Restricted,
}

struct State {
    authority: Authority,
    project: WeakEntity<Project>,
    trust: Trust,
    thread: OnceCell<WeakEntity<AcpThread>>,
    status: Cell<AcpIdeStatus>,
    pending: Cell<Option<PermissionRequestId>>,
    stop: async_channel::Sender<()>,
    identity: Option<async_channel::Receiver<()>>,
    interrupt: RefCell<Option<async_channel::Sender<()>>>,
    prompted: Cell<bool>,
}

pub(crate) struct Bridge {
    state: Rc<State>,
    _observers: Vec<Subscription>,
}

pub(crate) struct Advertisement {
    name: String,
    executable: PathBuf,
    pairing: String,
}

impl Advertisement {
    pub(crate) fn v1(self) -> v1::McpServer {
        v1::McpServer::Stdio(
            v1::McpServerStdio::new(self.name, self.executable)
                .args(vec![RELAY.into()])
                .env(vec![v1::EnvVariable::new(PAIR, self.pairing)]),
        )
    }

    pub(crate) fn v2(self) -> v2::McpServer {
        v2::McpServer::Stdio(
            v2::McpServerStdio::new(self.name, self.executable)
                .args(vec![RELAY.into()])
                .env(vec![v2::EnvVariable::new(PAIR, self.pairing)]),
        )
    }
}

impl Bridge {
    pub(crate) fn prepare(
        project: &Entity<Project>,
        dirs: &PathList,
        identity: Option<async_channel::Receiver<()>>,
        cx: &mut App,
    ) -> Option<(Self, Advertisement)> {
        if !allowed(project, cx)
            || identity
                .as_ref()
                .is_some_and(async_channel::Receiver::is_closed)
        {
            return None;
        }
        let trust = Trust::new(project, dirs, cx).ok()?;
        #[cfg(not(test))]
        let executable = std::env::current_exe().ok()?;
        #[cfg(test)]
        let executable = PathBuf::from(std::env::var_os("LUMA_TEST_ACP_RELAY")?);
        if !executable.is_absolute()
            || !executable.is_file()
            || dirs.paths().iter().any(|dir| executable.starts_with(dir))
        {
            return None;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).log_err()?;
        let port = listener.local_addr().log_err()?.port();
        let listener = TcpListener::try_from(listener).log_err()?;
        let instance = Uuid::new_v4();
        let host = Uuid::new_v4().simple().to_string();
        let client = Uuid::new_v4().simple().to_string();
        let advertisement = Advertisement {
            name: format!(
                "luma{}",
                instance
                    .simple()
                    .to_string()
                    .chars()
                    .take(12)
                    .collect::<String>()
            ),
            executable,
            pairing: format!("{port}/{host}{client}"),
        };
        let (stop, stopped) = async_channel::bounded(1);
        let state = Rc::new(State {
            authority: Authority {
                identity: Identity::Acp,
                ..Authority::new(instance)
            },
            project: project.downgrade(),
            trust,
            thread: OnceCell::new(),
            stop,
            identity,
            interrupt: RefCell::default(),
            prompted: Cell::new(false),
            status: Cell::new(AcpIdeStatus::NotDiscovered),
            pending: Cell::default(),
        });
        let mut observers = Vec::new();
        observers.push(cx.subscribe(project, {
            let state = Rc::downgrade(&state);
            move |project, event, cx| {
                if let Some(state) = state.upgrade()
                    && (matches!(
                        event,
                        project::Event::WorktreeAdded(_) | project::Event::RemoteIdChanged(Some(_))
                    ) || !allowed(&project, cx))
                {
                    state.status.set(AcpIdeStatus::Restricted);
                    state.close();
                }
            }
        }));
        observers.push(cx.observe_global::<SettingsStore>({
            let state = Rc::downgrade(&state);
            move |cx| {
                if let Some(state) = state.upgrade()
                    && state
                        .project
                        .upgrade()
                        .is_none_or(|project| !allowed(&project, cx))
                {
                    state.status.set(AcpIdeStatus::Restricted);
                    state.close();
                }
            }
        }));
        cx.spawn({
            let state = state.clone();
            async move |cx| {
                let revoked = state.trust.revoked.clone();
                let result = smol::future::or(
                    async {
                        let changed = async {
                            match &state.identity {
                                Some(identity) => identity.recv().await,
                                None => std::future::pending().await,
                            }
                        };
                        smol::future::or(stopped.recv(), smol::future::or(revoked.recv(), changed))
                            .await
                            .ok();
                        if revoked.is_closed() {
                            state.status.set(AcpIdeStatus::Restricted);
                        }
                        Ok(())
                    },
                    async {
                        let stream =
                            authenticate(listener, &host, &client, cx.background_executor())
                                .await?;
                        state.serve(stream, cx).await
                    },
                )
                .await;
                if result.is_err() {
                    log::debug!("ACP IDE channel ended before normal close");
                }
                state.close();
                cx.update(|cx| {
                    if let Some(thread) = state.thread.get().and_then(WeakEntity::upgrade) {
                        crate::resources::disconnect(&thread, cx);
                        crate::code::unshare(&thread, cx);
                    }
                    state.clear_prompt(cx);
                    state.notify(cx);
                });
            }
        })
        .detach();
        Some((
            Self {
                state,
                _observers: observers,
            },
            advertisement,
        ))
    }

    pub(crate) fn bind(&mut self, thread: &Entity<AcpThread>, cx: &mut App) {
        if self.state.thread.set(thread.downgrade()).is_err() {
            self.close();
            return;
        }
        self._observers.push(cx.subscribe(thread, {
            let state = Rc::downgrade(&self.state);
            move |_, event, _| {
                let Some(state) = state.upgrade() else { return };
                match event {
                    AcpThreadEvent::Stopped { .. }
                    | AcpThreadEvent::ActivityConfirmedIdle
                    | AcpThreadEvent::Error => state.cancel(),
                    AcpThreadEvent::ConnectionLost | AcpThreadEvent::LoadError(_) => state.close(),
                    _ => {}
                }
            }
        }));
    }

    pub(crate) fn start_prompt(&self) {
        self.state.cancel();
        self.state.prompted.set(true);
    }
    pub(crate) fn cancel(&self) {
        self.state.cancel();
    }
    pub(crate) fn close(&self) {
        self.state.close();
    }
    pub(crate) fn controls(&self) -> AcpIdeTools {
        AcpIdeTools {
            state: Rc::downgrade(&self.state),
            revision: self.state.authority.revision(),
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone)]
pub struct AcpIdeTools {
    state: Weak<State>,
    revision: u64,
}

impl AcpIdeTools {
    pub fn for_thread(thread: &Entity<AcpThread>, cx: &App) -> Option<Self> {
        let current = thread.read(cx);
        let connection = current.connection();
        let id = current.session_id();
        let tools = if let Some(connection) = connection.clone().downcast::<crate::AcpConnection>()
        {
            connection.ide_controls(id)
        } else {
            connection
                .clone()
                .downcast::<crate::AcpV2Connection>()?
                .ide_controls(id)
        }?;
        (tools.state.upgrade()?.thread.get()? == &thread.downgrade()).then_some(tools)
    }

    pub(crate) fn resource_owner(&self) -> Option<super::ResourceOwner> {
        if !matches!(
            self.status(),
            AcpIdeStatus::Discovered | AcpIdeStatus::AwaitingApproval
        ) {
            return None;
        }
        Some(self.state.upgrade()?.authority.resource_owner())
    }
    pub fn status(&self) -> AcpIdeStatus {
        let Some(state) = self.state.upgrade() else {
            return AcpIdeStatus::Disconnected;
        };
        if state.status.get() == AcpIdeStatus::Restricted {
            AcpIdeStatus::Restricted
        } else if state.stop.is_closed() {
            AcpIdeStatus::Disconnected
        } else if state.authority.revision() % 2 == 1 {
            AcpIdeStatus::Revoked
        } else if state.pending.get().is_some() {
            AcpIdeStatus::AwaitingApproval
        } else {
            state.status.get()
        }
    }

    pub fn is_request(&self, id: PermissionRequestId) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| state.pending.get() == Some(id) && !state.stop.is_closed())
    }

    pub fn last_read(&self) -> Option<i64> {
        let seconds = self
            .state
            .upgrade()?
            .authority
            .last_read
            .load(Ordering::Acquire);
        (seconds > 0).then_some(seconds as i64)
    }

    pub fn verify(&self, cx: &mut App) -> Result<()> {
        let state = self.state.upgrade().context("Session closed")?;
        ensure!(
            state.status.get() == AcpIdeStatus::Discovered,
            "IDE tool not discovered"
        );
        state.check(cx).map(|_| ())
    }

    pub fn toggle(&self, cx: &mut App) -> Result<()> {
        let state = self.state.upgrade().context("Session closed")?;
        state.check(cx)?;
        state
            .authority
            .epoch
            .compare_exchange(
                self.revision,
                self.revision + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| anyhow::anyhow!("IDE access changed"))?;
        state
            .authority
            .resource_generation
            .fetch_add(1, Ordering::AcqRel);
        if let Some(thread) = state.thread.get().and_then(WeakEntity::upgrade) {
            crate::resources::disconnect(&thread, cx);
            crate::code::unshare(&thread, cx);
        }
        state.interrupt();
        state.clear_prompt(cx);
        state.notify(cx);
        Ok(())
    }
}

fn source_matches(metadata: &Value, session: &str) -> bool {
    !session.is_empty() && metadata["ai.opencode/sessionID"].as_str() == Some(session)
}

async fn authenticate(
    listener: TcpListener,
    host: &str,
    client: &str,
    executor: &gpui::BackgroundExecutor,
) -> Result<TcpStream> {
    smol::future::or(
        async {
            let (mut stream, peer) = listener.accept().await?;
            drop(listener);
            ensure!(peer.ip().is_loopback(), "Non-local MCP peer");
            stream.set_nodelay(true)?;
            stream.write_all(host.as_bytes()).await?;
            let mut reply = [0; 32];
            stream.read_exact(&mut reply).await?;
            ensure!(reply == client.as_bytes(), "MCP pairing failed");
            stream.write_all(&[1]).await?;
            Ok(stream)
        },
        async {
            executor.timer(Duration::from_secs(60)).await;
            anyhow::bail!("ACP discovery expired")
        },
    )
    .await
}

impl State {
    fn notify(&self, cx: &mut App) {
        if let Some(thread) = self.thread.get().and_then(WeakEntity::upgrade) {
            thread.update(cx, |_, cx| cx.notify());
        }
    }

    fn interrupt(&self) {
        if let Some(sender) = self.interrupt.borrow_mut().take() {
            sender.close();
        }
    }

    fn cancel(&self) {
        self.prompted.set(false);
        self.authority.invalidate_pending();
        self.interrupt();
    }

    fn close(&self) {
        self.authority.revoke();
        self.stop.close();
        self.cancel();
    }

    fn clear_prompt(&self, cx: &mut App) {
        if let Some(id) = self.pending.take()
            && let Some(thread) = self.thread.get().and_then(WeakEntity::upgrade)
        {
            thread.update(cx, |thread, cx| thread.cancel_permission_request(id, cx));
        }
    }

    fn check(&self, cx: &mut App) -> Result<Entity<AcpThread>> {
        ensure!(
            !self.stop.is_closed()
                && self
                    .identity
                    .as_ref()
                    .is_none_or(|identity| !identity.is_closed()),
            "ACP connection ended"
        );
        let thread = self
            .thread
            .get()
            .and_then(WeakEntity::upgrade)
            .context("No active owner")?;
        let project = self.project.upgrade().context("Project closed")?;
        let root = self.trust.project_root(cx)?;
        let current = thread.read(cx);
        ensure!(
            current.project() == &project
                && allowed(&project, cx)
                && current.parent_session_id().is_none(),
            "Project access restricted"
        );
        ensure!(
            current
                .work_dirs()
                .is_some_and(|dirs| dirs.paths() == [root.read(cx).abs_path().to_path_buf()]),
            "Project folder changed"
        );
        Ok(thread)
    }

    async fn read(&self, params: &Value, cx: &mut AsyncApp) -> Result<usize> {
        let permit = self.authority.issue().context("Revoked")?;
        let (id, generation, answer) = cx.update(|cx| {
            let thread = self.check(cx)?;
            let current = thread.read(cx);
            ensure!(self.prompted.get() && current.status()==ThreadStatus::Generating, "No active prompt");
            // An endpoint selects a session configuration, but a pooled server can
            // be called on behalf of a different session. Never accept model input
            // or the foreground tab as evidence of the caller.
            if !source_matches(params, current.session_id().0.as_ref()) {
                self.status.set(AcpIdeStatus::UnverifiedSource);
                self.notify(cx);
                anyhow::bail!("Agent did not identify the calling session")
            }
            let generation = current.activity_generation();
            let request = v2::RequestPermissionRequest::new(
                current.session_id().clone(), ui::t("IDE project overview"),
                vec![
                    v2::PermissionOption::new("allow",ui::t("Allow once"),v2::PermissionOptionKind::AllowOnce),
                    v2::PermissionOption::new("deny",ui::t("Deny"),v2::PermissionOptionKind::RejectOnce),
                ],
            ).description(ui::t("Share only the indexed file count for this project with this session. No names or file contents."));
            let (id,answer) = thread.update(cx,|thread,cx|thread.request_permission(request,cx))?;
            self.status.set(AcpIdeStatus::Discovered);
            self.pending.set(Some(id));
            self.notify(cx);
            anyhow::Ok((id,generation,answer))
        })?;
        let (stop, interrupted) = async_channel::bounded(1);
        self.interrupt.replace(Some(stop));
        let answer = smol::future::or(
            async {
                interrupted.recv().await.ok();
                false
            },
            async {
                matches!(answer.await, v2::RequestPermissionOutcome::Selected(choice) if choice.option_id.0.as_ref()=="allow")
            },
        ).await;
        self.interrupt.borrow_mut().take();
        cx.update(|cx| {
            ensure!(self.pending.get() == Some(id), "Permission replaced");
            self.clear_prompt(cx);
            self.notify(cx);
            ensure!(
                answer && permit.valid(self.authority.instance),
                "Permission denied or expired"
            );
            let thread = self.check(cx)?;
            let current = thread.read(cx);
            ensure!(
                self.prompted.get()
                    && current.status() == ThreadStatus::Generating
                    && current.activity_generation() == generation,
                "Turn changed"
            );
            permit.read(&self.trust, cx)
        })
    }

    async fn serve(&self, stream: TcpStream, cx: &mut AsyncApp) -> Result<()> {
        let discovery_cx = cx.clone();
        super::serve_mcp(
            &cx.background_executor().clone(),
            stream,
            || {
                self.status.set(AcpIdeStatus::Discovered);
                discovery_cx.update(|cx| self.notify(cx));
            },
            true,
            async |metadata: &Value, request: Option<crate::code::Request>| {
                let Some(request) = request else {
                    return self
                        .read(metadata, cx)
                        .await
                        .map(|count| serde_json::json!({"version":1,"indexedFiles":count}));
                };
                let permit = self
                    .authority
                    .issue()
                    .context("revoked")?
                    .with_code(Some(request));
                let thread = cx.update(|cx| {
                    let thread = self.check(cx)?;
                    ensure!(
                        self.prompted.get()
                            && source_matches(metadata, thread.read(cx).session_id().0.as_ref()),
                        "restricted"
                    );
                    anyhow::Ok(thread)
                })?;
                let response = crate::code::invoke(&thread, &permit, cx).await?;
                cx.update(|cx| self.check(cx))?;
                ensure!(permit.valid_for_code() && self.prompted.get(), "revoked");
                Ok(response)
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn installed_stdio_command_keeps_spaces_and_unicode_in_one_path() -> Result<()> {
        for executable in [
            r"C:\Program Files\示例 Luma\zed.exe",
            "/Applications/示例 Luma.app/Contents/MacOS/zed",
        ] {
            let entry = || Advertisement {
                name: "fixture".to_owned(),
                executable: executable.into(),
                pairing: "test-only".into(),
            };
            for value in [
                serde_json::to_value(entry().v1())?,
                serde_json::to_value(entry().v2())?,
            ] {
                assert_eq!(value["command"], executable);
                assert_eq!(value["args"], json!([RELAY]));
                assert_eq!(value["env"][0]["name"], PAIR);
                assert!(!value["args"].to_string().contains("test-only"));
            }
        }
        Ok(())
    }

    #[test]
    fn acp_mcp_requires_the_current_session_not_a_model_claim() {
        let source = json!({"ai.opencode/sessionID":"one"});
        assert!(source_matches(&source, "one"));
        for invalid in [
            source,
            json!({"sessionId":"two"}),
            json!({"arguments":{"ai.opencode/sessionID":"two"}}),
            json!({}),
            Value::Null,
        ] {
            assert!(!source_matches(&invalid, "two"));
        }
        assert!(!source_matches(&json!({"ai.opencode/sessionID":""}), ""));
    }
}
