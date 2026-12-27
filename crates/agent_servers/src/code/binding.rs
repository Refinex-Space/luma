use super::*;
use acp_thread::{AcpThreadEvent, PermissionRequestId, ThreadStatus};
use agent_client_protocol::v2::schema as acp;
use gpui::{AsyncApp, Global};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Location {
    pub(super) buffer: Entity<Buffer>,
    pub path: ProjectPath,
    pub(super) version: clock::Global,
    pub range: Range<usize>,
    pub line: u32,
    pub column: u32,
}

impl Location {
    pub fn resolve(&self, project: &Entity<Project>, cx: &mut App) -> Result<Entity<Buffer>> {
        let buffer = self.buffer.clone();
        ensure!(ide::allowed(project, cx), "restricted");
        let trust = Trust::new(project, &project.read(cx).default_path_list(cx), cx)?;
        trust.check(cx)?;
        let target = Document::capture(project.read(cx), &buffer, self.range.clone(), false, cx)?;
        ensure!(
            target.path == self.path && target.version == self.version,
            "stale"
        );
        Ok(buffer)
    }
    pub(super) fn display(&self, cx: &App) -> Value {
        let end = self.buffer.read(cx).offset_to_point(self.range.end);
        json!({"worktree":self.path.worktree_id.to_proto(),"path":self.path.path.as_unix_str(),"line":self.line,"byteColumn":self.column,
            "endLine":end.row+1,"endByteColumn":end.column+1,
            "revision":format!("{:x}",self.version.iter().map(|time|u64::from(time.value)).sum::<u64>())})
    }
}

#[derive(Clone)]
pub struct Report {
    pub target: String,
    pub edits: bool,
    pub tasks: bool,
    pub undo_available: bool,
    pub locations: Vec<Location>,
    pub summary: String,
    pub activity: VecDeque<String>,
    pub preview: String,
    pub conflict: bool,
    pub running: bool,
    pub hunks: Vec<String>,
    pub failed: bool,
    pub action: String,
    pub(super) proof: Option<semantic::Proof>,
}
impl Report {
    pub(super) fn new(document: &Document, edits: bool, cx: &App) -> Self {
        let site = document.location(cx);
        Self {
            target: format!(
                "{}:{}:{}",
                document.path.path.as_unix_str(),
                site.line,
                site.column
            ),
            edits,
            tasks: false,
            undo_available: false,
            locations: vec![site],
            summary: String::new(),
            activity: VecDeque::new(),
            preview: String::new(),
            conflict: false,
            running: false,
            hunks: Vec::new(),
            failed: false,
            action: String::new(),
            proof: None,
        }
    }
}

struct QueuedLocations {
    paths: Vec<ProjectPath>,
    live: std::sync::Weak<std::sync::atomic::AtomicBool>,
}

struct Binding {
    session: Session,
    queued: RefCell<Vec<QueuedLocations>>,
    pending: Cell<Option<PermissionRequestId>>,
    owner: WeakEntity<AcpThread>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct Bindings(HashMap<EntityId, Rc<Binding>>);
impl Global for Bindings {}

fn binding(thread: &Entity<AcpThread>, cx: &App) -> Option<Rc<Binding>> {
    cx.try_global::<Bindings>()?
        .0
        .get(&thread.entity_id())
        .filter(|entry| {
            entry.owner == thread.downgrade()
                && !entry
                    .session
                    .0
                    .revoked
                    .load(std::sync::atomic::Ordering::Acquire)
                && !entry.session.0.trust.revoked.is_closed()
        })
        .cloned()
}

pub fn shared(thread: &Entity<AcpThread>, cx: &App) -> bool {
    binding(thread, cx).is_some()
}
pub fn report(thread: &Entity<AcpThread>, cx: &App) -> Option<Report> {
    Some(binding(thread, cx)?.session.0.report.borrow().clone())
}
pub fn is_approval(thread: &Entity<AcpThread>, id: PermissionRequestId, cx: &App) -> bool {
    binding(thread, cx).is_some_and(|entry| entry.pending.get() == Some(id))
}

fn release(id: EntityId, cx: &mut App) {
    if !cx.has_global::<Bindings>() {
        return;
    }
    if let Some(binding) = cx.global_mut::<Bindings>().0.remove(&id) {
        binding
            .session
            .0
            .revoked
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = binding.owner.upgrade() {
            thread.update(cx, |thread, cx| {
                if let Some(id) = binding.pending.take() {
                    thread.cancel_permission_request(id, cx);
                }
                cx.notify();
            });
        }
    }
}

pub fn unshare(thread: &Entity<AcpThread>, cx: &mut App) {
    release(thread.entity_id(), cx)
}

pub fn share(
    thread: &Entity<AcpThread>,
    buffer: &Entity<Buffer>,
    range: Range<usize>,
    edits: bool,
    cx: &mut App,
) -> Result<()> {
    let current = thread.read(cx);
    ensure!(
        current.parent_session_id().is_none()
            && !current.is_observation_closed()
            && current.status() == ThreadStatus::Idle,
        "session_unavailable"
    );
    let project = current.project().clone();
    let root = project.read(cx).default_path_list(cx);
    ensure!(
        current
            .work_dirs()
            .is_some_and(|dirs| dirs.paths() == root.paths()),
        "different_project"
    );
    let session = Session::new(&project, buffer, range, edits, cx)?;
    let id = thread.entity_id();
    release(id, cx);
    let subscriptions = vec![
        cx.observe_release(thread, move |_, cx| release(id, cx)),
        cx.subscribe(thread, move |_, event, _cx| {
            if matches!(
                event,
                AcpThreadEvent::ConnectionLost | AcpThreadEvent::LoadError(_)
            ) {
                _cx.defer(move |cx| release(id, cx));
            }
        }),
        cx.subscribe(&project, move |_, event, cx| {
            if matches!(
                event,
                project::Event::WorktreeAdded(_)
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreePathsChanged { .. }
                    | project::Event::RemoteIdChanged(Some(_))
            ) {
                release(id, cx);
            }
        }),
        cx.observe_global::<settings::SettingsStore>({
            let owner = thread.downgrade();
            move |cx| {
                if let Some(thread) = owner.upgrade()
                    && let Some(current) = binding(&thread, cx)
                {
                    if current.session.project(cx).is_err()
                        || !path_may_be_shared(&current.session.0.selection.borrow().path, cx)
                    {
                        release(id, cx);
                    } else {
                        current.queued.borrow_mut().retain(|queued| {
                            let Some(live) = queued.live.upgrade() else {
                                return false;
                            };
                            if queued
                                .paths
                                .iter()
                                .any(|path| !path_may_be_shared(path, cx))
                            {
                                live.store(false, std::sync::atomic::Ordering::Release);
                                return false;
                            }
                            true
                        });
                    }
                }
            }
        }),
    ];
    if !cx.has_global::<Bindings>() {
        cx.set_global(Bindings::default());
    }
    cx.global_mut::<Bindings>().0.insert(
        id,
        Rc::new(Binding {
            session,
            queued: RefCell::default(),
            owner: thread.downgrade(),
            pending: Cell::default(),
            _subscriptions: subscriptions,
        }),
    );
    thread.update(cx, |_, cx| cx.notify());
    Ok(())
}

pub fn evidence(thread: &Entity<AcpThread>, index: Option<usize>, cx: &mut App) -> Result<String> {
    let entry = binding(thread, cx).context("not_shared")?;
    let project = entry.session.project(cx)?;
    let report = entry.session.0.report.borrow();
    ensure!(
        !report.conflict && !report.running && !report.summary.is_empty(),
        "stale"
    );
    for location in &report.locations {
        location.resolve(&project, cx)?;
    }
    let source = entry.session.0.selection.borrow();
    if let Some(proof) = &report.proof {
        proof.verify(project.read(cx), &source.buffer, cx)?;
    }
    if matches!(report.action.as_str(), "git" | "diff") {
        verification::git_access(project.read(cx), &source, report.action == "diff", cx)?;
    }
    let data = if let Some(index) = index {
        report.hunks.get(index).context("stale")?
    } else {
        &report.summary
    };
    ensure!(data.len() <= MAX_OUTPUT && !blocked(data), "restricted");
    Ok(format!(
        "Luma IDE · {} · {}\n{}",
        report.action, report.target, data
    ))
}

pub fn undo_preview(thread: &Entity<AcpThread>, cx: &mut App) -> Result<String> {
    let entry = binding(thread, cx).context("not_shared")?;
    let project = entry.session.project(cx)?;
    ensure!(
        !entry.session.0.busy.get() && thread.read(cx).status() == ThreadStatus::Idle,
        "busy"
    );
    let history = entry.session.0.history.borrow();
    let change = history.last().context("nothing_to_undo")?;
    change.validate(project.read(cx), cx)?;
    Ok(change.preview.clone())
}

pub fn undo_editor_change(
    thread: &Entity<AcpThread>,
    preview: &str,
    cx: &mut App,
) -> Result<Task<Result<Value>>> {
    ensure!(undo_preview(thread, cx)? == preview, "stale");
    let entry = binding(thread, cx).context("not_shared")?;
    let session = entry.session.clone();
    let owner = thread.downgrade();
    let reference = session.0.reference.borrow().clone();
    let plan = session.prepare(
        Request {
            action: "undo".into(),
            reference: Some(reference),
            value: None,
        },
        cx,
    );
    Ok(cx.spawn(async move |cx| {
        let plan = plan.await?;
        let output = cx
            .update(|cx| {
                let owner = owner.upgrade().context("stale")?;
                ensure!(
                    !session.0.busy.get() && owner.read(cx).status() == ThreadStatus::Idle,
                    "busy"
                );
                anyhow::Ok(plan.execute(cx))
            })?
            .await?;
        owner.update(cx, |_, cx| cx.notify())?;
        Ok(output)
    }))
}

pub fn allow_tasks(thread: &Entity<AcpThread>, allow: bool, cx: &mut App) -> Result<()> {
    let binding = binding(thread, cx).context("not_shared")?;
    ensure!(
        binding.session.0.edits && !binding.session.0.busy.get(),
        "read_only"
    );
    binding.session.project(cx)?;
    ensure!(!allow || supports_tasks(thread, cx), "tasks_disabled");
    binding.session.0.tasks.set(allow);
    binding.session.0.report.borrow_mut().tasks = allow;
    thread.update(cx, |_, cx| cx.notify());
    Ok(())
}

fn display_status(status: &str) -> &'static str {
    match status {
        "ok" => ui::t("Completed"),
        "stale" => ui::t("Selection changed. Share it again."),
        "denied" => ui::t("Rejected"),
        "not_ready" => ui::t("Awaiting index"),
        "partial" => ui::t("Partial results"),
        "revoked" => ui::t("Revoked"),
        "restricted" | "read_only" | "tasks_disabled" => ui::t("Not available in this mode"),
        "unsupported" => ui::t("Not supported"),
        _ => ui::t("Failed"),
    }
}

fn reason(error: &anyhow::Error) -> &'static str {
    match error.to_string().as_str() {
        "stale" | "invalid_reference" | "stale_action" | "undo_conflict" => "stale",
        "revoked" => "revoked",
        "unsupported" => "unsupported",
        "not_ready" | "document_unavailable" => "not_ready",
        "read_only" => "read_only",
        "denied" => "denied",
        "tasks_disabled" => "tasks_disabled",
        "restricted" | "restricted_or_too_large" => "restricted",
        "invalid_patch" | "patch_conflict" | "invalid_edit" | "invalid_range" | "no_edits" => {
            "invalid_edit"
        }
        "timeout" => "timeout",
        _ => "failed",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Access {
    ReadOnly,
    Edit,
    Execute,
}

fn acp_mode(mode: &str) -> Access {
    match mode {
        "full-access" | "build" | "workspace-write" | "acceptEdits" => Access::Edit,
        _ => Access::ReadOnly,
    }
}

// The visual runner owns both ends of its isolated test connection. Production
// ACP mode labels alone cannot attest to unrestricted host process execution.
#[cfg(feature = "test-support")]
struct TestTaskOwner(WeakEntity<AcpThread>);
#[cfg(feature = "test-support")]
impl Global for TestTaskOwner {}
#[cfg(feature = "test-support")]
pub fn register_test_task_owner(thread: &Entity<AcpThread>, cx: &mut App) {
    cx.set_global(TestTaskOwner(thread.downgrade()));
}

fn policy(thread: &Entity<AcpThread>, cx: &App) -> Access {
    use crate::NativePermissionMode::*;
    if let Some(permissions) = crate::NativePermissions::for_thread(thread, cx) {
        return match permissions.selected() {
            FullAccess => Access::Execute,
            WorkspaceWrite | AutoReview => Access::Edit,
            ReadOnly => Access::ReadOnly,
        };
    }
    let current = thread.read(cx);
    let connection = current.connection();
    if connection.protocol_version().is_none() {
        // SDK modes are verified by the SDK bridge on the current tool-use ID.
        // Those modes never prove unrestricted host task execution.
        return if crate::NativeProvider::from_id(&connection.agent_id()).is_some_and(|agent| {
            matches!(
                agent,
                crate::NativeProvider::Claude | crate::NativeProvider::OpenCode
            )
        }) {
            Access::Edit
        } else {
            Access::ReadOnly
        };
    }
    let mut modes = Vec::new();
    if let Some(legacy) = connection.session_modes(current.session_id(), cx) {
        let selected = legacy.current_mode();
        if !legacy.all_modes().iter().any(|mode| mode.value == selected) {
            return Access::ReadOnly;
        }
        modes.push(acp_mode(&selected.0));
    }
    if let Some(settings) = connection.session_config_options(current.session_id(), cx) {
        if settings.is_read_only() {
            return Access::ReadOnly;
        }
        let mut seen = BTreeSet::new();
        for option in settings.config_options() {
            if !seen.insert(option.config_id.0.clone()) {
                return Access::ReadOnly;
            }
            if option.category == Some(acp::SessionConfigOptionCategory::Mode)
                || matches!(
                    option.config_id.0.as_ref(),
                    "mode" | "permission" | "permission_mode" | "sandbox" | "agent"
                )
            {
                let acp::SessionConfigKind::Select(select) = &option.kind else {
                    return Access::ReadOnly;
                };
                let value = acp::SessionConfigOptionValue::id(select.current_value.clone());
                if !crate::acp::config_option_supports_value(&option, &value) {
                    return Access::ReadOnly;
                }
                let access = acp_mode(&select.current_value.0);
                #[cfg(feature = "test-support")]
                let access = if select.current_value.0.as_ref() == "full-access"
                    && cx
                        .try_global::<TestTaskOwner>()
                        .is_some_and(|owner| owner.0 == thread.downgrade())
                {
                    Access::Execute
                } else {
                    access
                };
                modes.push(access);
            }
        }
    }
    modes.into_iter().min().unwrap_or(Access::ReadOnly)
}

pub(crate) fn can_edit(thread: &Entity<AcpThread>, cx: &App) -> bool {
    policy(thread, cx) >= Access::Edit
}

pub fn supports_tasks(thread: &Entity<AcpThread>, cx: &App) -> bool {
    policy(thread, cx) == Access::Execute
}

impl Binding {
    // Report locations change on the next request. A queued reply must retain
    // its own paths until the transport consumes it, never the document text.
    fn protect_locations(&self, permit: &ide::Permit, cx: &App) -> Result<()> {
        let paths: Vec<_> = self
            .session
            .0
            .report
            .borrow()
            .locations
            .iter()
            .map(|location| location.path.clone())
            .collect();
        ensure!(
            paths.iter().all(|path| path_may_be_shared(path, cx)),
            "revoked"
        );
        let live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut queued = self.queued.borrow_mut();
        queued.retain(|reply| reply.live.strong_count() != 0);
        queued.push(QueuedLocations {
            paths,
            live: std::sync::Arc::downgrade(&live),
        });
        permit.bind_delivery(std::sync::Arc::new(move || {
            live.load(std::sync::atomic::Ordering::Acquire)
        }))
    }

    fn live(
        &self,
        permit: &ide::Permit,
        generation: u64,
        cx: &mut App,
    ) -> Result<Entity<AcpThread>> {
        ensure!(permit.valid_for_code(), "revoked");
        let thread = self.owner.upgrade().context("revoked")?;
        let project = self.session.project(cx)?;
        let current = thread.read(cx);
        ensure!(
            current.project() == &project
                && current.parent_session_id().is_none()
                && !current.is_observation_closed()
                && current.status() == ThreadStatus::Generating
                && current.activity_generation() == generation
                && current.work_dirs().is_some_and(
                    |dirs| dirs.paths() == project.read(cx).default_path_list(cx).paths()
                ),
            "revoked"
        );
        if let Some(request) = permit.code_request().filter(|r| r.writes()) {
            let policy = policy(&thread, cx);
            ensure!(policy != Access::ReadOnly, "read_only");
            ensure!(
                !request.runs() || policy == Access::Execute,
                "tasks_disabled"
            );
        }
        Ok(thread)
    }

    async fn process(
        &self,
        permit: &ide::Permit,
        request: Request,
        generation: u64,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let action = request.action.clone();
        let plan = cx
            .update(|cx| {
                self.live(permit, generation, cx)?;
                anyhow::Ok(self.session.prepare(request, cx))
            })?
            .await?;
        let answer = cx.update(|cx| {
            let thread = self.live(permit, generation, cx)?;
            self.session.0.report.borrow_mut().preview = plan.detail.clone();
            let title = if plan.request.runs() {
                ui::t("Run project task")
            } else if plan.request.writes() {
                ui::t("Review editor changes")
            } else {
                ui::t("Share editor results")
            };
            let request = acp::RequestPermissionRequest::new(
                thread.read(cx).session_id().clone(),
                title,
                vec![
                    acp::PermissionOption::new(
                        "allow",
                        ui::t("Allow once"),
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        "deny",
                        ui::t("Deny"),
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                ],
            )
            .description(plan.detail.clone());
            let (id, answer) =
                thread.update(cx, |thread, cx| thread.request_permission(request, cx))?;
            self.pending.set(Some(id));
            thread.update(cx, |_, cx| cx.notify());
            anyhow::Ok(answer)
        })?;
        let accepted = matches!(answer.await,acp::RequestPermissionOutcome::Selected(selected) if selected.option_id.0.as_ref()=="allow");
        self.pending.take();
        ensure!(accepted, "denied");
        let result = cx
            .update(|cx| {
                self.live(permit, generation, cx)?;
                anyhow::Ok(plan.execute(cx))
            })?
            .await?;
        cx.update(|cx| {
            self.live(permit, generation, cx)?;
            self.protect_locations(permit, cx)
        })?;
        ensure!(result["action"] == action, "invalid_result");
        Ok(result)
    }
}

pub(crate) async fn invoke(
    thread: &Entity<AcpThread>,
    permit: &ide::Permit,
    cx: &mut AsyncApp,
) -> Result<Value> {
    let request = permit.code_request().context("invalid_arguments")?.clone();
    if request.action.contains('.') {
        return crate::resources::invoke(thread, permit, request, cx).await;
    }
    let (entry, generation) = cx.update(|cx| {
        anyhow::Ok((
            binding(thread, cx).context("not_shared")?,
            thread.read(cx).activity_generation(),
        ))
    })?;
    let session = &entry.session.0;
    permit.bind_selection(session.revoked.clone())?;
    ensure!(!session.busy.replace(true), "busy");
    session.report.borrow_mut().running = true;
    let cleanup = util::defer({
        let entry = entry.clone();
        let cx = cx.clone();
        move || {
            entry.session.0.busy.set(false);
            entry.session.0.report.borrow_mut().running = false;
            if let Some(id) = entry.pending.take() {
                cx.update(|cx| {
                    cx.defer(move |cx| {
                        if let Some(thread) = entry.owner.upgrade() {
                            thread
                                .update(cx, |thread, cx| thread.cancel_permission_request(id, cx));
                        }
                    })
                });
            }
        }
    });
    let action = request.action.clone();
    let started = Instant::now();
    let monitor = cx.clone();
    let watchdog = async {
        loop {
            monitor
                .background_executor()
                .timer(Duration::from_millis(100))
                .await;
            monitor.update(|cx| entry.live(permit, generation, cx))?;
            ensure!(started.elapsed() < Duration::from_secs(85), "timeout");
        }
    };
    let result = smol::future::or(entry.process(permit, request, generation, cx), watchdog).await;
    let status = match &result {
        Ok(value) if value["data"]["success"] == false => "failed",
        Ok(value) if value["data"]["status"] == "not_ready" => "not_ready",
        Ok(value) if value["data"]["status"] == "partial" => "partial",
        Ok(_) => "ok",
        Err(error) => reason(error),
    };
    cleanup.abort();
    session.busy.set(false);
    let pending = entry.pending.take();
    {
        let mut report = session.report.borrow_mut();
        report.running = false;
        report.conflict = status == "stale";
        report.failed = status == "failed";
        if result.is_err() {
            report.hunks.clear();
            report.action = action.clone();
            report.proof = None;
            report.summary = display_status(status).into();
        }
        if report.activity.len() >= 8 {
            report.activity.pop_back();
        }
        let name = report.target.rsplit('/').next().unwrap_or_default();
        let label = if status == "stale" {
            ui::t("Conflict")
        } else {
            display_status(status)
        };
        let line = format!(
            "{action} · {label} · {name} · {} ms",
            started.elapsed().as_millis()
        );
        report.activity.push_front(line);
    }
    thread.update(cx, |thread, cx| {
        if let Some(id) = pending {
            thread.cancel_permission_request(id, cx);
        }
        cx.notify();
    });
    result.map_err(|_| anyhow::anyhow!(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gpui::test]
    async fn queued_locations_use_their_own_visible_paths(cx: &mut gpui::TestAppContext) {
        use acp_thread::{AgentConnection, StubAgentConnection};
        let fixture = super::super::tests::Fixture::new(cx)
            .await
            .expect("project");
        let project = &fixture.project;
        let thread = cx
            .update(|cx| {
                Rc::new(StubAgentConnection::new()).new_session(
                    project.clone(),
                    project.read(cx).default_path_list(cx),
                    cx,
                )
            })
            .await
            .expect("thread");
        let (first, second) = cx.update(|cx| {
            share(&thread, &fixture.buffer, 3..8, false, cx).expect("grant");
            let binding = binding(&thread, cx).expect("active grant");
            let read = |buffer: &Entity<Buffer>| {
                let location = Document::capture(project.read(cx), buffer, 3..7, false, cx)
                    .expect("visible")
                    .location(cx);
                binding.session.0.report.borrow_mut().locations = vec![location];
                let request = Request::parse(&json!({"action":"selection"})).expect("request");
                let permit = ide::Authority::fixture(Uuid::new_v4())
                    .issue()
                    .expect("permit")
                    .with_code(Some(request));
                permit
                    .bind_selection(binding.session.0.revoked.clone())
                    .expect("bound");
                binding
                    .protect_locations(&permit, cx)
                    .expect("visible response");
                permit
            };
            (read(&fixture.other), read(&fixture.buffer))
        });
        assert!(first.valid_for_code() && second.valid_for_code());
        let change = |hidden: bool, cx: &mut gpui::TestAppContext| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |user| {
                    user.project.worktree.private_files = hidden
                        .then(|| serde_json::from_value(json!(["**/other.rs"])).expect("settings"));
                })
            });
            cx.run_until_parked();
        };
        change(true, cx);
        change(false, cx);
        assert!(!first.valid_for_code());
        assert!(second.valid_for_code());
        let value =
            json!({"version":1,"action":"selection","data":{"marker":"before-policy-update"}});
        assert!(
            !first
                .code_result(value.clone())
                .to_string()
                .contains("before-policy-update")
        );
        assert!(
            second
                .code_result(value)
                .to_string()
                .contains("before-policy-update")
        );
    }
    #[test]
    fn unknown_permissions_do_not_open_a_host_task() {
        for name in [
            "",
            "default",
            "plan",
            "review",
            "WRITE",
            "read-only",
            "unknown",
        ] {
            assert_eq!(acp_mode(name), Access::ReadOnly);
        }
        assert_eq!(acp_mode("build"), Access::Edit);
        assert_eq!(acp_mode("full-access"), Access::Edit);
    }
}
