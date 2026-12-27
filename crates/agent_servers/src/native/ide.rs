//! Advertising a schema grants no access. The project overview and the
//! explicitly shared document have separate authorization lifetimes.
pub(crate) mod acp;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod terminal;
use super::{Connection, launch::Trust, runtime::Command};
use crate::session::Reader;
use acp_thread::AcpThread;
use anyhow::{Context as _, Result, ensure};
use gpui::{App, Entity, WeakEntity};
use project::{DisableAiSettings, Project};
use serde_json::{Value, json};
use settings::Settings as _;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const OVERVIEW: &str = "luma_project_overview_v1";
pub(super) const TIMEOUT: Duration = Duration::from_secs(90);

pub(crate) fn allowed(project: &Entity<Project>, cx: &App) -> bool {
    let project = project.read(cx);
    let mut trees = project.visible_worktrees(cx);
    let Some(first) = trees.next() else {
        return false;
    };
    let location = settings::SettingsLocation {
        worktree_id: first.read(cx).id(),
        path: util::rel_path::RelPath::empty(),
    };
    project.is_local()
        && !project.is_shared()
        && trees.next().is_none()
        && !DisableAiSettings::get_global(cx).disable_ai
        && !DisableAiSettings::get(Some(location), cx).disable_ai
}

pub(super) fn definition() -> Value {
    json!({"type":"function","name":OVERVIEW,
        "description":"Read the IDE index count of non-ignored files for this project. Requires one user approval. No file contents, paths or names.",
        "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
        "outputSchema":{"type":"object","properties":{"version":{"type":"integer","const":1},"indexedFiles":{"type":"integer","minimum":0}},"required":["version","indexedFiles"],"additionalProperties":false},
        "deferLoading":false})
}

pub(super) fn validate(params: &Value) -> Result<String> {
    ensure!(
        params["namespace"].is_null() && params["tool"] == OVERVIEW,
        "Unknown IDE tool"
    );
    ensure!(
        params["arguments"]
            .as_object()
            .is_some_and(|arguments| arguments.is_empty()),
        "Invalid IDE tool arguments"
    );
    let id = super::codex::string(params, "callId")?;
    ensure!(id.len() <= 256, "Invalid IDE call identifier");
    Ok(id)
}

async fn serve_mcp(
    executor: &gpui::BackgroundExecutor,
    stream: impl futures::AsyncRead + futures::AsyncWrite + Unpin,
    mut discovered: impl FnMut(),
    code: bool,
    mut read: impl AsyncFnMut(&Value, Option<crate::code::Request>) -> Result<Value>,
) -> Result<()> {
    use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, io::BufReader};
    let (reader, mut writer) = stream.split();
    let mut reader = BufReader::new(reader);
    let mut initialized = false;
    let mut seen = std::collections::HashSet::new();
    loop {
        let mut line = Vec::new();
        if (&mut reader)
            .take(65537)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        ensure!(
            line.len() <= 65536 && line.last() == Some(&b'\n'),
            "Invalid MCP frame"
        );
        let frame: Value = serde_json::from_slice(&line)?;
        ensure!(frame["jsonrpc"] == "2.0", "Invalid MCP protocol");
        let id = &frame["id"];
        let method = frame["method"].as_str().context("Missing method")?;
        if frame.get("id").is_none() && method.starts_with("notifications/") {
            continue;
        }
        ensure!(
            id.is_i64() || id.as_str().is_some_and(|text| text.len() <= 256),
            "Invalid request"
        );
        let params = &frame["params"];
        let result = match method {
            "initialize" if !initialized => {
                let version = match params["protocolVersion"].as_str() {
                    Some("2025-06-18") => "2025-06-18",
                    _ => "2025-11-25",
                };
                initialized = true;
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"luma","version":"1"}})
            }
            "tools/list" if initialized => {
                discovered();
                let schema = definition();
                let tool = json!({"name":schema["name"],"description":schema["description"],"inputSchema":schema["inputSchema"],"outputSchema":schema["outputSchema"],
                    "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}});
                let mut tools = vec![tool];
                if code {
                    for schema in [crate::code::definition(), crate::resources::definition()] {
                        tools.push(json!({"name":schema["name"],"description":schema["description"],"inputSchema":schema["inputSchema"],"outputSchema":schema["outputSchema"],
                        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true}}));
                    }
                }
                json!({"tools":tools})
            }
            "tools/call" if initialized => {
                let request = json!({"tool":params["name"],"arguments":params["arguments"],"callId":id.to_string()});
                let parsed = if code && params["name"] == crate::resources::NAME {
                    crate::resources::parse(&params["arguments"]).map(Some)
                } else if code && params["name"] == crate::code::NAME {
                    crate::code::Request::parse(&params["arguments"]).map(Some)
                } else {
                    validate(&request).map(|_| None)
                };
                let answer = if seen.len() < 256
                    && seen.insert(id.clone())
                    && let Ok(parsed) = parsed
                {
                    // Stop on disconnect, cancellation or pipelining. A late
                    // answer cannot be reused on the next invocation.
                    smol::future::or(
                        async {
                            let mut probe = [0];
                            reader.read_exact(&mut probe).await?;
                            anyhow::bail!("MCP request withdrawn")
                        },
                        async {
                            smol::future::or(
                                async { Ok(read(&params["_meta"], parsed).await) },
                                async {
                                    executor.timer(TIMEOUT).await;
                                    anyhow::bail!("MCP read timed out")
                                },
                            )
                            .await
                        },
                    )
                    .await?
                } else {
                    Err(anyhow::anyhow!("invalid_arguments"))
                };
                match answer {
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value})
                    }
                    Err(error) => {
                        let message = match error.to_string().as_str() {
                            "invalid_arguments" => "invalid_arguments",
                            "not_shared" => "not_shared",
                            "stale" => "stale",
                            "read_only" => "read_only",
                            "not_ready" => "not_ready",
                            "unsupported" => "unsupported",
                            "restricted" => "restricted",
                            "tasks_disabled" => "tasks_disabled",
                            "busy" => "busy",
                            "invalid_edit" => "invalid_edit",
                            "timeout" => "timeout",
                            "failed" => "failed",
                            "verify_state" => "verify_state",
                            "revoked" => "revoked",
                            _ => "IDE read denied",
                        };
                        json!({"isError":true,"content":[{"type":"text","text":message}]})
                    }
                }
            }
            "ping" => json!({}),
            _ => {
                let error = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method unavailable"}});
                writer.write_all(format!("{error}\n").as_bytes()).await?;
                continue;
            }
        };
        let response = json!({"jsonrpc":"2.0","id":id,"result":result});
        writer.write_all(format!("{response}\n").as_bytes()).await?;
    }
}

#[derive(Clone)]
enum Identity {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Terminal,
    Acp,
    Codex(u64),
    Claude([u8; 32]),
    OpenCode,
    #[cfg(any(test, feature = "test-support"))]
    Fixture,
    Unavailable,
}

#[derive(Clone)]
pub(crate) struct Authority {
    identity: Identity,
    pub(super) ssh_profile: Arc<std::sync::RwLock<Option<[u8; 32]>>>,
    instance: Uuid,
    epoch: Arc<AtomicU64>,
    resource_generation: Arc<AtomicU64>,
    last_read: Arc<AtomicU64>,
}

#[derive(Clone)]
pub(crate) struct Permit {
    code: Option<crate::code::Request>,
    sharing: Arc<std::sync::OnceLock<Arc<AtomicBool>>>,
    delivery: Arc<std::sync::OnceLock<crate::resources::Live>>,
    authority: Authority,
    revision: u64,
    structured: bool,
    cancelled: Arc<AtomicBool>,
    pub deadline: Instant,
}

#[derive(Clone)]
pub(crate) struct ResourceOwner {
    authority: Authority,
    generation: u64,
}
impl ResourceOwner {
    pub(crate) fn ssh_profile(&self) -> Option<[u8; 32]> {
        self.live().then_some(())?;
        *self.authority.ssh_profile.read().ok()?
    }
    pub(crate) fn live(&self) -> bool {
        self.generation == self.authority.resource_generation.load(Ordering::Acquire)
            && self.authority.revision().is_multiple_of(2)
            && self.authority.is_current()
    }
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.authority.instance == other.authority.instance
            && Arc::ptr_eq(
                &self.authority.resource_generation,
                &other.authority.resource_generation,
            )
    }
}

pub(crate) fn resource_owner(thread: &Entity<AcpThread>, cx: &App) -> Option<ResourceOwner> {
    if let Some(tools) = SessionTools::for_thread(thread, cx) {
        return (tools.available && !tools.revoked()).then(|| tools.authority.resource_owner());
    }
    acp::AcpIdeTools::for_thread(thread, cx)?.resource_owner()
}
impl Authority {
    fn resource_owner(&self) -> ResourceOwner {
        ResourceOwner {
            generation: self.resource_generation.load(Ordering::Acquire),
            authority: self.clone(),
        }
    }

    pub fn new(instance: Uuid) -> Self {
        Self {
            instance,
            identity: Identity::Codex(super::auth::identity_epoch()),
            ssh_profile: Arc::default(),
            epoch: Arc::default(),
            resource_generation: Arc::default(),
            last_read: Arc::default(),
        }
    }
    // The bridge has a private process, not a shared CLI login. Its epoch
    // is retired on identity change, trust loss or a broken connection.
    pub fn open_code(instance: Uuid) -> Self {
        Self {
            identity: Identity::OpenCode,
            ..Self::new(instance)
        }
    }

    pub(super) fn observe_open_code_model(&self, model: Option<&str>, state: &str) -> Result<()> {
        use sha2::{Digest as _, Sha256};
        let requested = model
            .filter(|id| !id.is_empty())
            .map(|id| Sha256::digest(id.as_bytes()).into());
        let mut profile = self
            .ssh_profile
            .write()
            .map_err(|_| anyhow::anyhow!("Agent profile unavailable"))?;
        // A request can retire a previously confirmed route. Only a receipt may
        // make a new route eligible for project-scoped authorization.
        let next = match state {
            "confirmed" => requested,
            "requested" if requested == *profile => return Ok(()),
            _ => None,
        };
        if next != *profile || !matches!(state, "confirmed" | "requested") {
            self.invalidate_pending();
            *profile = next;
        }
        Ok(())
    }

    pub fn invalidate_pending(&self) {
        self.epoch.fetch_add(2, Ordering::AcqRel);
        // ACP rotates its pending ticket every turn. Only a new pairing or
        // disconnect retires a share. A native reconnect retires both.
        if !matches!(self.identity, Identity::Acp) {
            self.resource_generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn claude(instance: Uuid, key: Option<[u8; 32]>) -> Self {
        let identity = match key {
            Some(key) => Identity::Claude(key),
            None => Identity::Unavailable,
        };
        Self {
            identity,
            ..Self::new(instance)
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(instance: Uuid) -> Self {
        Self {
            identity: Identity::Fixture,
            ..Self::new(instance)
        }
    }

    pub fn is_current(&self) -> bool {
        match self.identity {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Identity::Terminal => true,
            Identity::OpenCode | Identity::Acp => true,
            Identity::Codex(epoch) => {
                epoch.is_multiple_of(2) && epoch == super::auth::identity_epoch()
            }
            Identity::Claude(expected) => std::env::var_os("ANTHROPIC_API_KEY")
                .is_some_and(|key| super::launch::claude_identity(&key) == expected),
            #[cfg(any(test, feature = "test-support"))]
            Identity::Fixture => true,
            Identity::Unavailable => false,
        }
    }

    fn revision(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
    pub fn issue(&self) -> Option<Permit> {
        let revision = self.revision();
        (self.is_current() && revision.is_multiple_of(2)).then(|| Permit {
            authority: self.clone(),
            revision,
            code: None,
            sharing: Default::default(),
            delivery: Default::default(),
            structured: false,
            cancelled: Arc::default(),
            deadline: Instant::now() + TIMEOUT,
        })
    }
    pub fn revoke(&self) {
        self.epoch.fetch_or(1, Ordering::AcqRel);
        self.resource_generation.fetch_add(1, Ordering::AcqRel);
    }
}

impl Permit {
    pub(crate) fn bind_delivery(&self, live: crate::resources::Live) -> Result<()> {
        self.delivery
            .set(live)
            .map_err(|_| anyhow::anyhow!("duplicate_request"))
    }

    pub(crate) fn bind_selection(&self, lease: Arc<AtomicBool>) -> Result<()> {
        self.sharing
            .set(lease)
            .map_err(|_| anyhow::anyhow!("duplicate_request"))
    }
    pub fn code_request(&self) -> Option<&crate::code::Request> {
        self.code.as_ref()
    }
    pub fn with_code(mut self, request: Option<crate::code::Request>) -> Self {
        self.code = request;
        self
    }
    pub fn valid_for_code(&self) -> bool {
        self.valid(self.authority.instance) && self.code.is_some()
    }
    pub fn code_result(&self, answer: Value) -> Value {
        let valid = self.valid_for_code()
            && answer["version"] == 1
            && self
                .code_request()
                .is_some_and(|req| answer["action"] == req.action);
        if !valid {
            let reason = answer
                .as_str()
                .filter(|reason| {
                    matches!(
                        *reason,
                        "stale"
                            | "not_ready"
                            | "unsupported"
                            | "revoked"
                            | "read_only"
                            | "denied"
                            | "not_shared"
                            | "tasks_disabled"
                            | "invalid_edit"
                            | "restricted"
                            | "timeout"
                            | "busy"
                            | "failed"
                            | "verify_state"
                            | "invalid_arguments"
                    )
                })
                .unwrap_or("denied");
            return if self.structured {
                json!({"success":false,"errorMessage":reason})
            } else {
                response(Err(reason))
            };
        }
        if self.structured {
            json!({"success":true,"structuredContent":answer})
        } else {
            json!({"success":true,"contentItems":[{"type":"inputText","text":answer.to_string()}]})
        }
    }

    pub fn structured(mut self, enabled: bool) -> Self {
        self.structured = enabled;
        self
    }

    pub fn result(&self, files: Result<usize, &str>) -> Value {
        if self.structured {
            match files {
                Ok(count) => {
                    json!({"success":true,"structuredContent":{"version":1,"indexedFiles":count}})
                }
                Err(message) => json!({"success":false,"errorMessage":message}),
            }
        } else {
            response(files)
        }
    }

    pub fn withdraw(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn valid(&self, instance: Uuid) -> bool {
        !self.cancelled.load(Ordering::Acquire)
            && self.delivery.get().is_none_or(|live| live())
            && self
                .sharing
                .get()
                .is_none_or(|revoked| !revoked.load(Ordering::Acquire))
            && self.authority.is_current()
            && self.authority.instance == instance
            && self.authority.revision() == self.revision
            && Instant::now() < self.deadline
    }

    pub fn read(&self, trust: &Trust, cx: &mut App) -> Result<usize> {
        ensure!(self.valid(self.authority.instance), "IDE access expired");
        let tree = trust.project_root(cx)?;
        let tree = tree.read(cx);
        ensure!(
            tree.root_entry().is_some() && !tree.is_single_file() && tree.completed_scan_id() > 0,
            "Project index unavailable"
        );
        if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            self.authority
                .last_read
                .store(now.as_secs(), Ordering::Release);
        }
        Ok(tree.visible_file_count())
    }
}

pub(super) fn response(files: Result<usize, &str>) -> Value {
    let text = match files {
        Ok(files) => json!({"version":1,"indexedFiles":files}).to_string(),
        Err(reason) => reason.to_owned(),
    };
    json!({"success":files.is_ok(),"contentItems":[{"type":"inputText","text":text}]})
}

#[derive(Clone)]
pub struct SessionTools {
    thread: WeakEntity<AcpThread>,
    authority: Authority,
    revision: u64,
    pub facts: Reader,
    pub available: bool,
}

impl SessionTools {
    pub fn for_thread(thread: &Entity<AcpThread>, cx: &App) -> Option<Self> {
        let current = thread.read(cx);
        let connection = current.connection().clone().downcast::<Connection>()?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(current.session_id())?;
        if session.thread != thread.downgrade()
            || session.commands.is_closed()
            || session.trust.revoked.is_closed()
        {
            return None;
        }
        Some(Self {
            thread: thread.downgrade(),
            authority: session.authority.clone(),
            revision: session.authority.revision(),
            facts: session.facts.clone()?,
            available: session.config.supports("ide-read"),
        })
    }

    pub fn revoked(&self) -> bool {
        self.revision % 2 == 1
    }

    pub fn last_read(&self) -> Option<i64> {
        let seconds = self.authority.last_read.load(Ordering::Acquire);
        (seconds > 0).then_some(seconds as i64)
    }

    pub fn verify(&self, cx: &mut App) -> Result<()> {
        let thread = self.thread.upgrade().context("Session is closed")?;
        let current = thread.read(cx);
        let connection = current
            .connection()
            .clone()
            .downcast::<Connection>()
            .context("Session changed")?;
        let sessions = connection.sessions.borrow();
        let session = sessions
            .get(current.session_id())
            .context("Session expired")?;
        ensure!(
            self.available
                && session.thread == self.thread
                && session.authority.instance == self.authority.instance
                && !session.commands.is_closed(),
            "Session changed"
        );
        session.check(cx)
    }

    pub fn toggle(&self, cx: &mut App) -> Result<()> {
        let thread = self.thread.upgrade().context("Session is closed")?;
        let current = thread.read(cx);
        let connection = current
            .connection()
            .clone()
            .downcast::<Connection>()
            .context("Session changed")?;
        let sessions = connection.sessions.borrow();
        let session = sessions
            .get(current.session_id())
            .context("Session expired")?;
        session.check(cx)?;
        ensure!(
            self.available
                && session.thread == self.thread
                && session.authority.instance == self.authority.instance,
            "Session changed"
        );
        // Invalidate even already enqueued answers before scheduling the withdrawal.
        session
            .authority
            .epoch
            .compare_exchange(
                self.revision,
                self.revision + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| anyhow::anyhow!("IDE access changed"))?;
        session
            .authority
            .resource_generation
            .fetch_add(1, Ordering::AcqRel);
        crate::resources::disconnect(&thread, cx);
        crate::code::unshare(&thread, cx);
        session
            .commands
            .try_send(Command::AccessChanged)
            .map_err(|_| anyhow::anyhow!("Native runtime is busy"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn withdrawing_a_selection_invalidates_queued_replies_without_closing_the_connection()
    -> Result<()> {
        let authority = Authority::new(Uuid::new_v4());
        let request = crate::code::Request::parse(&json!({"action":"selection"}))?;
        let permit = authority.issue().expect("active").with_code(Some(request));
        let queued = permit.clone();
        let revoked = Arc::new(AtomicBool::new(false));
        permit.bind_selection(revoked.clone())?;
        assert!(queued.valid_for_code());
        revoked.store(true, Ordering::Release);
        assert!(!queued.valid_for_code());
        assert!(
            queued
                .bind_selection(Arc::new(AtomicBool::new(false)))
                .is_err()
        );
        assert!(!queued.valid_for_code());
        assert!(authority.issue().is_some());
        Ok(())
    }
    #[test]
    fn a_new_pair_or_native_reconnect_cannot_restore_an_old_resource_confirmation() {
        let native = Authority::fixture(Uuid::new_v4());
        let old = native.resource_owner();
        assert!(old.live());
        native.invalidate_pending();
        assert!(!old.live() && !old.matches(&native.resource_owner()));
        let acp = Authority {
            identity: Identity::Acp,
            ..Authority::new(Uuid::new_v4())
        };
        let old = acp.resource_owner();
        acp.invalidate_pending();
        assert!(old.live() && old.matches(&acp.resource_owner()));
        acp.revoke();
        assert!(!old.live());
    }

    #[test]
    fn open_code_profile_changes_invalidate_issued_ssh_tickets() -> Result<()> {
        let authority = Authority::open_code(Uuid::new_v4());
        authority.observe_open_code_model(Some("first/model"), "confirmed")?;
        let first = authority.resource_owner();
        assert!(first.ssh_profile().is_some());
        let permit = authority.issue().context("first ticket")?;
        authority.observe_open_code_model(Some("first/model"), "requested")?;
        assert!(first.live());
        authority.observe_open_code_model(Some("second/model"), "redirected")?;
        assert!(!first.live() && !permit.valid(authority.instance));
        let blocked = authority.resource_owner();
        assert!(blocked.ssh_profile().is_none());
        authority.observe_open_code_model(Some("second/model"), "confirmed")?;
        let second = authority.resource_owner();
        assert!(second.ssh_profile().is_some() && !blocked.live());
        authority.observe_open_code_model(None, "unconfirmed")?;
        assert!(!second.live() && authority.resource_owner().ssh_profile().is_none());
        Ok(())
    }

    #[test]
    fn discovery_and_reopening_never_authorize_a_read() {
        let first = Authority::new(Uuid::new_v4());
        let second = Authority::new(Uuid::new_v4());
        let ticket = first.issue().expect("prompt");
        assert!(!ticket.valid(second.instance));
        let concurrent = first.issue().expect("second call");
        concurrent.withdraw();
        assert!(!concurrent.valid(first.instance));
        assert!(ticket.valid(first.instance));
        first.revoke();
        assert!(!ticket.valid(first.instance));
        assert!(first.issue().is_none());
        assert!(second.issue().is_some());
        assert!(
            validate(&json!({"callId":"same","tool":OVERVIEW,"arguments":{"session":"other"}}))
                .is_err()
        );
        assert!(
            validate(&json!({"callId":"same","tool":OVERVIEW,"arguments":{"path":"/"}})).is_err()
        );
        assert_eq!(response(Err("denied"))["success"], false);
    }
}
