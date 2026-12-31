use super::*;
use acp_thread::{AcpThreadEvent, PermissionRequestId, ThreadStatus};
use agent_client_protocol::v2::schema as acp;
use gpui::{AsyncApp, Global};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Location {
    pub(super) buffer: Entity<Buffer>,
    pub(super) evidence: Option<Rc<Evidence>>,
    pub path: ProjectPath,
    pub(super) version: TargetVersion,
    pub range: Range<usize>,
    pub line: u32,
    pub column: u32,
}

impl Location {
    pub fn resolve(&self, project: &Entity<Project>, cx: &mut App) -> Result<Entity<Buffer>> {
        let evidence = self.evidence.as_ref().context("revoked")?;
        ensure!(evidence.verify(cx)? == *project, "stale");
        self.resolve_document(project, cx)
    }

    fn resolve_document(&self, project: &Entity<Project>, cx: &mut App) -> Result<Entity<Buffer>> {
        let buffer = self.buffer.clone();
        ensure!(ide::allowed(project, cx), "restricted");
        let trust = Trust::new(project, &project.read(cx).default_path_list(cx), cx)?;
        trust.check(cx)?;
        let target = Document::capture(project.read(cx), &buffer, self.range.clone(), false, cx)?;
        ensure!(
            target.path == self.path && target.target_version() == self.version,
            "stale"
        );
        Ok(buffer)
    }
    pub(super) fn display(&self, cx: &App) -> Value {
        let end = self.buffer.read(cx).offset_to_point(self.range.end);
        json!({"worktree":self.path.worktree_id.to_proto(),"path":self.path.path.as_unix_str(),"line":self.line,"byteColumn":self.column,
            "endLine":end.row+1,"endByteColumn":end.column+1,
            "revision":format!("{:x}",self.version.clock.iter().map(|time|u64::from(time.value)).sum::<u64>())})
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
    pub(super) evidence: Option<Rc<Evidence>>,
}
impl Report {
    pub(super) fn bind(&mut self, session: &Session, proof: Option<semantic::Proof>) {
        let evidence = Rc::new(Evidence {
            task_generation: session.0.task_generation.get(),
            scope: Rc::downgrade(&session.0),
            proof,
        });
        for location in &mut self.locations {
            location.evidence = Some(evidence.clone());
        }
        self.evidence = Some(evidence);
    }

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
            evidence: None,
        }
    }
}

struct QueuedLocations {
    targets: HashMap<ProjectPath, TargetVersion>,
    evidence: Rc<Evidence>,
    live: std::sync::Weak<std::sync::atomic::AtomicBool>,
}

impl QueuedLocations {
    fn validate(&self, cx: &mut App) -> Result<()> {
        let project = self.evidence.verify(cx)?;
        for (path, version) in &self.targets {
            let buffer = version.buffer.upgrade().context("stale")?;
            let target = Document::capture(project.read(cx), &buffer, 0..0, false, cx)?;
            ensure!(
                target.path == *path && target.target_version() == *version,
                "stale"
            );
        }
        Ok(())
    }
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
                    | project::Event::Closed
            ) {
                release(id, cx);
            } else if matches!(
                event,
                project::Event::WorktreeUpdatedEntries(..)
                    | project::Event::BufferEdited { .. }
                    | project::Event::DeletedEntry(..)
                    | project::Event::DiagnosticsUpdated { .. }
                    | project::Event::LanguageServerRemoved(_)
                    | project::Event::LanguageServerAdded(..)
            ) {
                recheck_queued(id, cx);
            }
        }),
        cx.observe(&project, move |_, cx| recheck_queued(id, cx)),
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
                        recheck_queued(id, cx);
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
    if let Some(evidence) = &report.evidence {
        ensure!(evidence.verify(cx)? == project, "stale");
    }
    for location in &report.locations {
        location.resolve_document(&project, cx)?;
    }
    let source = entry.session.0.selection.borrow();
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
    if !allow {
        let generation = &binding.session.0.task_generation;
        generation.set(generation.get().wrapping_add(1));
        let mut report = binding.session.0.report.borrow_mut();
        if report.action == "test" {
            report.conflict = true;
        }
        drop(report);
        recheck_queued(thread.entity_id(), cx);
    }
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

fn recheck_queued(id: EntityId, cx: &mut App) {
    let Some(binding) = cx
        .try_global::<Bindings>()
        .and_then(|entries| entries.0.get(&id))
        .cloned()
    else {
        return;
    };
    binding.queued.borrow_mut().retain(|queued| {
        let Some(live) = queued.live.upgrade() else {
            return false;
        };
        if queued.validate(cx).is_err() {
            live.store(false, std::sync::atomic::Ordering::Release);
            return false;
        }
        true
    });
}

impl Binding {
    // Report locations change on the next request. A queued reply must retain
    // its own paths until the transport consumes it, never the document text.
    fn protect_locations(&self, permit: &ide::Permit, cx: &mut App) -> Result<()> {
        let report = self.session.0.report.borrow();
        let live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reply = QueuedLocations {
            targets: report
                .locations
                .iter()
                .map(|location| (location.path.clone(), location.version.clone()))
                .collect(),
            evidence: report.evidence.clone().context("revoked")?,
            live: std::sync::Arc::downgrade(&live),
        };
        reply.validate(cx)?;
        let mut queued = self.queued.borrow_mut();
        queued.retain(|reply| reply.live.strong_count() != 0);
        queued.push(reply);
        let revoked = self.session.0.trust.revoked.clone();
        permit.bind_delivery(std::sync::Arc::new(move || {
            !revoked.is_closed() && live.load(std::sync::atomic::Ordering::Acquire)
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
            if let Some(proof) = &plan.proof {
                proof.verify(&self.session.project(cx)?, &plan.source.buffer, cx)?;
            }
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
            report.evidence = None;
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
    use util::path;

    fn java_adapter() -> language::FakeLspAdapter {
        language::FakeLspAdapter {
            name: "jdtls",
            initializer: Some(Box::new(|server| {
                server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move {
                        let sources = path!("/orders/src");
                        let response = match params.command.as_str() {
                            "java.project.getAll" => {
                                let uri = lsp::Uri::from_file_path(path!("/orders")).ok().context("URI")?;
                                json!([uri])
                            }
                            "java.project.listSourcePaths" => json!({
                                "status":true, "data":[{"projectName":"orders","path":sources}]
                            }),
                            "java.project.getSettings" => json!({
                                "org.eclipse.jdt.ls.core.natureIds":[
                                    "org.eclipse.jdt.core.javanature", "org.eclipse.m2e.core.maven2Nature"
                                ],
                                "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":sources}]
                            }),
                            command => bail!("unexpected JDT command {command}"),
                        };
                        Ok(Some(response))
                    },
                );
                server.set_request_handler::<lsp::request::References, _, _>(|_, _| async {
                    let uri = lsp::Uri::from_file_path(path!("/orders/src/Invoice.java"))
                        .ok()
                        .context("reference")?;
                    Ok(Some(vec![lsp::Location::new(
                        uri,
                        lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 13)),
                    )]))
                });
            })),
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                references_provider: Some(lsp::OneOf::Left(true)),
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    struct JavaFixture {
        project: Entity<Project>,
        thread: Entity<AcpThread>,
        binding: Rc<Binding>,
        _registration: project::lsp_store::OpenLspBufferHandle,
        server: Option<lsp::FakeLanguageServer>,
        servers: Option<futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer>>,
    }

    fn dependency_pom(version: u32) -> Vec<u8> {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId>
            <artifactId>orders</artifactId><version>1</version><dependencies><dependency>
            <groupId>example</groupId><artifactId>policy</artifactId><version>{version}</version>
            </dependency></dependencies></project>"
        )
        .into_bytes()
    }

    impl JavaFixture {
        async fn new(with_jdt: bool, cx: &mut gpui::TestAppContext) -> Result<Self> {
            use acp_thread::{AgentConnection, StubAgentConnection};
            use futures::StreamExt as _;
            use language::{Language, LanguageConfig, LanguageMatcher};
            use std::sync::Arc;
            let fixture = super::super::tests::Fixture::new(cx).await?;
            let project = fixture.project;
            let fs = project.read_with(cx, |project, _| project.fs().as_fake());
            fs.insert_file(path!("/orders/pom.xml"), dependency_pom(1))
                .await;
            fs.insert_tree(
                path!("/orders/src"),
                json!({"Order.java": "class Order {}", "Invoice.java":"class Invoice {}"}),
            )
            .await;
            cx.run_until_parked();
            let mut servers = with_jdt.then(|| {
                let languages = project.read_with(cx, |project, _| project.languages().clone());
                languages.add(Arc::new(Language::new(
                    LanguageConfig {
                        name: "Java".into(),
                        matcher: Arc::new(LanguageMatcher {
                            path_suffixes: vec!["java".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                )));
                languages.register_fake_lsp("Java", java_adapter())
            });
            let (source, registration) = project
                .update(cx, |project, cx| {
                    project.open_local_buffer_with_lsp(path!("/orders/src/Order.java"), cx)
                })
                .await?;
            let server = if let Some(servers) = servers.as_mut() {
                let server = servers.next().await.context("JDT")?;
                cx.run_until_parked();
                cx.executor().advance_clock(Duration::from_secs(1));
                cx.run_until_parked();
                Some(server)
            } else {
                None
            };
            let thread = cx
                .update(|cx| {
                    Rc::new(StubAgentConnection::new()).new_session(
                        project.clone(),
                        project.read(cx).default_path_list(cx),
                        cx,
                    )
                })
                .await?;
            let binding = cx.update(|cx| {
                share(&thread, &source, 6..11, false, cx)?;
                binding(&thread, cx).context("grant")
            })?;
            Ok(Self {
                project,
                thread,
                binding,
                _registration: registration,
                server,
                servers,
            })
        }

        fn prepare(
            &self,
            action: &str,
            value: Option<&str>,
            cx: &mut gpui::TestAppContext,
        ) -> Task<Result<Plan>> {
            let session = &self.binding.session;
            let request = Request {
                action: action.into(),
                reference: (action != "selection").then(|| session.0.reference.borrow().clone()),
                value: value.map(str::to_owned),
            };
            cx.update(|cx| session.prepare(request, cx))
        }

        async fn approve(&self, plan: Plan, cx: &mut gpui::TestAppContext) -> Result<ide::Permit> {
            let permit = ide::Authority::fixture(Uuid::new_v4())
                .issue()
                .context("permit")?
                .with_code(Some(plan.request.clone()));
            permit.bind_selection(self.binding.session.0.revoked.clone())?;
            cx.update(|cx| plan.execute(cx)).await?;
            cx.update(|cx| self.binding.protect_locations(&permit, cx))?;
            ensure!(permit.valid_for_code());
            Ok(permit)
        }

        fn link(&self, cx: &gpui::TestAppContext) -> Location {
            cx.read(|cx| report(&self.thread, cx))
                .expect("approved report")
                .locations
                .into_iter()
                .next()
                .expect("link")
        }
    }

    #[gpui::test]
    async fn queued_test_results_expire_on_unlisted_production_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = JavaFixture::new(true, cx).await.expect("project");
        let session = &fixture.binding.session;
        let permit = ide::Authority::fixture(Uuid::new_v4())
            .issue()
            .expect("permit")
            .with_code(Some(Request {
                action: "test".into(),
                reference: Some(session.0.reference.borrow().clone()),
                value: Some("Invoice".into()),
            }));
        permit
            .bind_selection(session.0.revoked.clone())
            .expect("selection");
        cx.update(|cx| {
            let project = fixture.project.read(cx);
            let target = project
                .find_project_path(path!("/orders/src/Invoice.java"), cx)
                .expect("target");
            let proof = verification::TestTarget::capture(project, target, "Invoice".into());
            session.0.tasks.set(true);
            let mut report = session.0.report.borrow_mut();
            report.summary = "Passed".into();
            report.action = "test".into();
            report.bind(session, Some(semantic::Proof::Test(proof)));
            drop(report);
            fixture
                .binding
                .protect_locations(&permit, cx)
                .expect("queue");
            evidence(&fixture.thread, None, cx).expect("still current");
        });
        let link = fixture.link(cx);
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_file(
            path!("/orders/src/Policy.java"),
            b"class Policy {}".to_vec(),
        )
        .await;
        cx.run_until_parked();
        assert!(!permit.valid_for_code());
        assert!(cx.update(|cx| evidence(&fixture.thread, None, cx)).is_err());
        assert!(cx.update(|cx| link.resolve(&fixture.project, cx)).is_err());
    }

    #[gpui::test]
    async fn queued_test_results_expire_without_jdt_on_build_changes_and_revocation(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fixture = JavaFixture::new(false, cx).await.expect("project");
        let source = fixture.binding.session.0.selection.borrow().buffer.clone();
        fixture.binding = cx.update(|cx| {
            share(&fixture.thread, &source, 6..11, true, cx).expect("editable session");
            binding(&fixture.thread, cx).expect("grant")
        });
        let session = &fixture.binding.session;
        let permit = ide::Authority::fixture(Uuid::new_v4())
            .issue()
            .expect("permit")
            .with_code(Some(Request {
                action: "test".into(),
                reference: Some(session.0.reference.borrow().clone()),
                value: Some("Invoice".into()),
            }));
        permit
            .bind_selection(session.0.revoked.clone())
            .expect("selection");
        cx.update(|cx| {
            let project = fixture.project.read(cx);
            let target = project
                .find_project_path(path!("/orders/src/Invoice.java"), cx)
                .expect("target");
            let proof = verification::TestTarget::capture(project, target, "Invoice".into());
            session.0.tasks.set(true);
            let mut report = session.0.report.borrow_mut();
            report.summary = "Passed".into();
            report.action = "test".into();
            report.bind(session, Some(semantic::Proof::Test(proof)));
            drop(report);
            fixture
                .binding
                .protect_locations(&permit, cx)
                .expect("queue");
            evidence(&fixture.thread, None, cx).expect("still current");
        });
        let link = fixture.link(cx);
        let proof = session
            .0
            .report
            .borrow()
            .evidence
            .clone()
            .expect("evidence");
        cx.update(|cx| allow_tasks(&fixture.thread, false, cx))
            .expect("disable");
        session.0.tasks.set(true);
        assert!(cx.update(|cx| proof.verify(cx)).is_err());
        assert!(cx.update(|cx| link.resolve(&fixture.project, cx)).is_err());
        let refreshed = cx.update(|_| {
            let mut report = session.0.report.borrow_mut();
            report.bind(session, proof.proof.clone());
            report.evidence.clone().expect("renewed")
        });
        cx.update(|cx| refreshed.verify(cx))
            .expect("current before POM edit");
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_file(path!("/orders/pom.xml"), dependency_pom(2))
            .await;
        cx.run_until_parked();
        assert!(cx.update(|cx| refreshed.verify(cx)).is_err());
        assert!(!permit.valid_for_code());
        assert!(cx.update(|cx| evidence(&fixture.thread, None, cx)).is_err());
        assert!(cx.update(|cx| link.resolve(&fixture.project, cx)).is_err());
    }

    #[gpui::test]
    async fn queued_references_expire_on_target_changes(cx: &mut gpui::TestAppContext) {
        use fs::Fs as _;
        let fixture = JavaFixture::new(true, cx).await.expect("Java worktree");
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        let references = async |cx: &mut gpui::TestAppContext| {
            let plan = fixture
                .prepare("references", None, cx)
                .await
                .expect("JDT references");
            let permit = fixture.approve(plan, cx).await.expect("approved");
            let target = cx
                .read(|cx| report(&fixture.thread, cx))
                .expect("report")
                .locations
                .into_iter()
                .find(|location| location.path.path.as_unix_str() == "src/Invoice.java")
                .expect("target");
            (permit, target)
        };
        let (queued, target) = references(cx).await;
        cx.update(|cx| target.resolve(&fixture.project, cx))
            .expect("visible");
        fs.insert_file(path!("/orders/.gitignore"), b"src/Invoice.java\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(
            cx.update(|cx| target.resolve(&fixture.project, cx))
                .is_err()
        );
        fs.insert_file(path!("/orders/.gitignore"), Vec::new())
            .await;
        cx.run_until_parked();
        assert!(
            !queued.valid_for_code(),
            "unignoring the file must not revive a queued reply"
        );
        let (queued, target) = references(cx).await;
        let buffer = cx
            .update(|cx| target.resolve(&fixture.project, cx))
            .expect("restored");
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(6..13, "Itinerary")], None, cx)
        });
        cx.run_until_parked();
        assert!(
            !queued.valid_for_code(),
            "the source remained unchanged but the reference moved"
        );
        let (queued, _) = references(cx).await;
        let path = std::path::Path::new(path!("/orders/src/Invoice.java"));
        fs.remove_file(path, Default::default())
            .await
            .expect("remove target");
        cx.run_until_parked();
        assert!(!queued.valid_for_code());
        fs.insert_file(path, b"class Invoice {}".to_vec()).await;
        cx.run_until_parked();
        assert!(
            !queued.valid_for_code(),
            "a new file at the same path is not the target"
        );
    }

    #[gpui::test]
    async fn all_local_links_require_the_original_grant(cx: &mut gpui::TestAppContext) {
        let mut fixture = JavaFixture::new(false, cx).await.expect("trusted source");
        for (action, value) in [
            ("initial", None),
            ("selection", None),
            ("replace", Some("Invoice")),
        ] {
            if action != "initial" {
                let plan = fixture.prepare(action, value, cx).await.expect("preview");
                fixture.approve(plan, cx).await.expect("approved");
            }
            let link = fixture.link(cx);
            fixture.binding = cx.update(|cx| {
                let source = link.resolve(&fixture.project, cx).expect("current link");
                unshare(&fixture.thread, cx);
                assert!(
                    link.resolve(&fixture.project, cx).is_err(),
                    "{action} link survived revocation"
                );
                share(&fixture.thread, &source, link.range.clone(), true, cx).expect("new grant");
                assert!(
                    link.resolve(&fixture.project, cx).is_err(),
                    "{action} link survived reauthorization"
                );
                binding(&fixture.thread, cx).expect("active")
            });
        }
    }

    #[gpui::test]
    async fn pom_only_changes_invalidate_index_approval_and_evidence(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = JavaFixture::new(true, cx)
            .await
            .expect("trusted Maven worktree");
        let references = fixture
            .prepare("references", None, cx)
            .await
            .expect("JDT references");
        let preview = fixture
            .prepare("java", None, cx)
            .await
            .expect("project and SDK");
        assert!(
            matches!(&preview.operation, Operation::Read(data) if data["records"].as_array().is_some_and(|records| !records.is_empty()))
        );
        let spring = fixture
            .prepare("spring", Some("beans"), cx)
            .await
            .expect("Spring");
        let queued = fixture.approve(spring, cx).await.expect("approve Spring");
        let link = fixture.link(cx);
        cx.update(|cx| link.resolve(&fixture.project, cx))
            .expect("fresh link");
        cx.update(|cx| evidence(&fixture.thread, None, cx))
            .expect("current evidence");

        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_file(path!("/orders/pom.xml"), dependency_pom(2))
            .await;
        cx.run_until_parked();
        assert!(
            matches!(cx.update(|cx| references.execute(cx)).await, Err(error) if error.to_string() == "stale")
        );
        assert!(
            matches!(fixture.prepare("references", None, cx).await, Err(error) if error.to_string() == "not_ready")
        );
        assert!(
            matches!(cx.update(|cx| preview.execute(cx)).await, Err(error) if error.to_string() == "stale")
        );
        assert!(
            matches!(cx.update(|cx| evidence(&fixture.thread, None, cx)), Err(error) if error.to_string() == "stale")
        );
        assert!(!queued.valid_for_code());
        assert!(cx.update(|cx| link.resolve(&fixture.project, cx)).is_err());
        let fresh = fixture
            .prepare("java", Some("maven_model"), cx)
            .await
            .expect("fresh Maven query while JDT is waiting for sync");
        cx.update(|cx| fresh.execute(cx))
            .await
            .expect("approve new generation");
    }

    #[gpui::test]
    async fn generated_revision_and_replaced_server_invalidate_java_plans(
        cx: &mut gpui::TestAppContext,
    ) {
        use project::java_project::JavaSemanticState;
        let mut fixture = JavaFixture::new(true, cx).await.expect("Java worktree");
        let project = &fixture.project;
        let tree = fixture.link(cx).path.worktree_id;
        let version = |cx: &gpui::TestAppContext| {
            let state = project.read_with(cx, |project, _| project.java_semantic_state(tree, None));
            let JavaSemanticState::Ready(version) = state else {
                panic!("expected ready import, got {state:?}")
            };
            version
        };
        let model = format!("<project><groupId>example</groupId><artifactId>orders</artifactId>
            <version>1</version><build><sourceDirectory>{}/src/main/java</sourceDirectory></build></project>",
            path!("/orders"));
        let sync = |cx: &mut gpui::TestAppContext| {
            project
                .update(cx, |project, cx| {
                    project.apply_processing_fixture(tree, &model, cx)
                })
                .expect("Maven fixture");
            cx.run_until_parked();
        };
        project.update(cx, |project, cx| project.maven(cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        sync(cx);
        let initial = version(cx);
        let plan = fixture
            .prepare("references", None, cx)
            .await
            .expect("references");
        let index = fixture
            .prepare("java", Some("project"), cx)
            .await
            .expect("model");
        sync(cx);
        let generated = version(cx);
        assert_eq!(generated.server, initial.server);
        assert_eq!(generated.import, initial.import);
        assert_ne!(generated.generated, initial.generated);
        for pending in [plan, index] {
            assert!(
                matches!(cx.update(|cx|pending.execute(cx)).await, Err(error) if error.to_string() == "stale")
            );
        }
        let plan = fixture
            .prepare("references", None, cx)
            .await
            .expect("fresh references");
        let index = fixture
            .prepare("java", Some("project"), cx)
            .await
            .expect("fresh model");
        project.update(cx, |project, cx| {
            project.restart_language_servers_for_buffers(
                vec![plan.source.buffer.clone()],
                Default::default(),
                cx,
            );
        });
        cx.run_until_parked();
        fixture.server = Some(
            fixture
                .servers
                .as_mut()
                .expect("JDT registry")
                .try_recv()
                .expect("replacement JDT"),
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_ne!(version(cx).server, initial.server);
        for pending in [plan, index] {
            assert!(
                matches!(cx.update(|cx|pending.execute(cx)).await, Err(error) if error.to_string() == "stale")
            );
        }
        fixture
            .prepare("references", None, cx)
            .await
            .expect("new server accepts new queries");
    }

    #[gpui::test]
    async fn ending_sharing_revokes_queued_java_results_and_their_links(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = JavaFixture::new(false, cx).await.expect("Maven worktree");
        let plan = fixture
            .prepare("java", Some("modules"), cx)
            .await
            .expect("modules");
        let queued = fixture.approve(plan, cx).await.expect("approved result");
        let link = fixture.link(cx);
        cx.update(|cx| {
            let source = link.resolve(&fixture.project, cx).expect("current link");
            unshare(&fixture.thread, cx);
            share(&fixture.thread, &source, link.range.clone(), false, cx)
                .expect("new sharing session");
            assert!(!queued.valid_for_code());
            assert!(
                link.resolve(&fixture.project, cx).is_err(),
                "stale link survived new grant"
            );
        });
    }

    #[gpui::test]
    async fn reimport_retires_action_ids_even_for_identical_edits(cx: &mut gpui::TestAppContext) {
        let fixture = JavaFixture::new(true, cx).await.expect("Java worktree");
        fixture
            .server
            .as_ref()
            .expect("JDT")
            .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                |request, _| async move {
                    Ok(Some(serde_json::from_value(json!([{
                        "title": "Rename Order",
                        "edit": {"changes": {(request.text_document.uri.as_str()): [
                            {"range": request.range, "newText": "Invoice"}
                        ]}}
                    }]))?))
                },
            );
        let action_id = |plan: &Plan| {
            let Operation::Read(data) = &plan.operation else {
                panic!("expected actions")
            };
            data["actions"][0]["id"]
                .as_str()
                .expect("proposal id")
                .to_owned()
        };
        let first = fixture
            .prepare("actions", None, cx)
            .await
            .expect("first action");
        let original = action_id(&first);
        let tree = first.source.path.worktree_id;
        let queued = fixture.approve(first, cx).await.expect("approve actions");
        fixture
            .project
            .update(cx, |project, cx| project.refresh_java_project(tree, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(!queued.valid_for_code());
        let next = fixture
            .prepare("actions", None, cx)
            .await
            .expect("new import");
        assert_ne!(action_id(&next), original);
    }

    #[gpui::test]
    async fn hiding_descriptor_after_approval_blocks_delivery_and_reuse(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = JavaFixture::new(false, cx)
            .await
            .expect("trusted Maven worktree");
        let plan = fixture
            .prepare("java", Some("maven_model"), cx)
            .await
            .expect("Maven preview");
        let queued = fixture.approve(plan, cx).await.expect("approve Maven");
        let pending = fixture
            .prepare("spring", Some("beans"), cx)
            .await
            .expect("Spring");
        let publishing = cx.update(|cx| pending.execute(cx));
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |user| {
                user.project.worktree.private_files =
                    Some(serde_json::from_value(json!(["**/pom.xml"])).expect("settings"));
            })
        });
        assert!(matches!(publishing.await, Err(error) if error.to_string() == "stale"));
        assert!(cx.read(|cx| shared(&fixture.thread, cx)));
        assert!(cx.update(|cx| evidence(&fixture.thread, None, cx)).is_err());
        assert!(!queued.valid_for_code());
    }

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
            let mut read = |buffer: &Entity<Buffer>| {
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
