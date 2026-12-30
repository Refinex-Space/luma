use std::{
    process::ExitStatus,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::Result;
use collections::{HashMap, HashSet};
use gpui::{
    App, AppContext, AsyncWindowContext, Context, Entity, EntityId, Global, Subscription, Task,
    TaskExt, WeakEntity,
};
use language::Buffer;
use project::{
    Project, ProjectPath, TaskSourceKind, WorktreeId,
    debugger::java::PreparedJavaApplication,
    project_settings::ProjectSettings,
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
use remote::ConnectionState;
use settings::Settings as _;
use task::{
    DebugScenario, ResolvedTask, SaveStrategy, SharedTaskContext, SpawnInTerminal, TaskContext,
    TaskHook, TaskTemplate, TaskVariables, VariableName,
};
use ui::Window;
use util::ResultExt as _;

use crate::{Pane, SaveIntent, Toast, Workspace, notifications::NotificationId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledTaskResult {
    Success,
    Failure,
    SpawnFailed,
    Cancelled,
}

type TaskCompletionHandler = Box<dyn FnOnce(ScheduledTaskResult, &mut AsyncWindowContext)>;

type AfterStop = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningTask {
    pub id: task::TaskId,
    pub label: String,
    pub run_id: u64,
    pub stopping: bool,
    pub can_stop: bool,
}

pub trait RunningTaskControl {
    fn can_stop(&self, cx: &App) -> bool;
    fn stop(&self, cx: &mut App) -> bool;
}

#[derive(Clone)]
pub struct TaskLaunch(Rc<Launch>, Option<Rc<JavaLaunch>>);

struct JavaLaunch {
    application: PreparedJavaApplication,
    active_item: Option<EntityId>,
}

#[derive(Clone, PartialEq, Eq)]
struct TaskRoot {
    id: WorktreeId,
    tree: Option<EntityId>,
    access: Option<WorktreeTrustVersion>,
}

struct Launch {
    owner: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    store: EntityId,
    roots: Vec<TaskRoot>,
    revision: Option<(EntityId, u64)>,
    document: Option<(TaskDocument, TaskSourceKind)>,
    revoked: Arc<AtomicBool>,
    _subscriptions: Vec<Subscription>,
    id: task::TaskId,
    label: String,
    run_id: u64,
}

/// The task picker queries a specific runnable provider. A code lens can instead
/// originate from another server registered for the same document.
pub fn task_source_is_current(
    project: &Project,
    buffer: &Buffer,
    source: &TaskSourceKind,
    cx: &App,
) -> bool {
    if let TaskSourceKind::Language { name } = source {
        return buffer.language().is_some_and(|language| {
            language.name().0 == *name
                && language.context_provider().is_some()
                && language::language_settings::LanguageSettings::for_buffer(buffer, cx)
                    .tasks
                    .enabled
        });
    }
    let TaskSourceKind::Lsp { server, .. } = source else {
        return true;
    };
    let Some(language) = buffer.language() else {
        return false;
    };
    let Some(name) = language
        .context_provider()
        .and_then(|provider| provider.lsp_task_source())
    else {
        return false;
    };
    ProjectSettings::get_global(cx)
        .lsp
        .get(&name)
        .is_none_or(|settings| settings.enable_lsp_tasks)
        && project.language_server_id_for_name(buffer, &name, cx) == Some(*server)
        && document_source_is_current(project, buffer, source, cx)
}

fn document_source_is_current(
    project: &Project,
    buffer: &Buffer,
    source: &TaskSourceKind,
    cx: &App,
) -> bool {
    let TaskSourceKind::Lsp {
        language_name,
        server,
    } = source
    else {
        return true;
    };
    if buffer
        .language()
        .is_none_or(|language| language.name().0 != *language_name)
    {
        return false;
    }
    if !project.is_local() {
        return project
            .language_server_statuses(cx)
            .any(|(id, _)| id == *server);
    }
    let store = project.lsp_store();
    let store = store.read(cx);
    store.language_server_for_id(*server).is_some()
        && store
            .language_server_ids_for_opened_buffer(buffer.remote_id())
            .is_some_and(|servers| servers.contains(server))
}

#[derive(Clone)]
pub struct TaskDocument {
    buffer: WeakEntity<Buffer>,
    path: Option<ProjectPath>,
    language: Option<language::LanguageId>,
    version: clock::Global,
    selection: Option<CheckSelection>,
}

type CheckSelection = Rc<dyn Fn(&Entity<Buffer>, &App) -> bool>;

impl TaskDocument {
    fn capture(buffer: &Entity<Buffer>, cx: &App) -> Self {
        let document = buffer.read(cx);
        Self {
            buffer: buffer.downgrade(),
            path: document
                .file()
                .map(|file| ProjectPath::from_file(file.as_ref(), cx)),
            language: document.language().map(|language| language.id()),
            version: document.version(),
            selection: None,
        }
    }

    pub fn for_selection(
        buffer: &Entity<Buffer>,
        selected: impl Fn(&Entity<Buffer>, &App) -> bool + 'static,
        cx: &App,
    ) -> Self {
        Self {
            selection: Some(Rc::new(selected)),
            ..Self::capture(buffer, cx)
        }
    }

    pub fn current(&self, project: &Project, source: &TaskSourceKind, cx: &App) -> bool {
        let Some(buffer) = self.buffer.upgrade() else {
            return false;
        };
        let current = buffer.read(cx);
        current.version() == self.version
            && current.language().map(|language| language.id()) == self.language
            && current
                .file()
                .map(|file| ProjectPath::from_file(file.as_ref(), cx))
                == self.path
            && current
                .file()
                .is_none_or(|file| !file.is_private() && !file.disk_state().is_deleted())
            && project.buffer_for_id(current.remote_id(), cx).as_ref() == Some(&buffer)
            && match &self.selection {
                Some(selected) => {
                    selected(&buffer, cx) && task_source_is_current(project, current, source, cx)
                }
                None => document_source_is_current(project, current, source, cx),
            }
    }
}

struct ActiveRun {
    launch: TaskLaunch,
    control: Rc<dyn RunningTaskControl>,
    stop_on_release: bool,
    stopping: bool,
    after_stop: Option<AfterStop>,
}

#[derive(Default)]
struct TaskRuns(HashMap<EntityId, Vec<ActiveRun>>);

impl Global for TaskRuns {}

fn configuration_revision(project: &Project, cx: &App) -> Option<(EntityId, u64)> {
    let inventory = project.task_store().read(cx).task_inventory()?;
    Some((
        inventory.entity_id(),
        inventory.read(cx).configuration_revision(),
    ))
}

impl TaskRoot {
    fn capture(project: &Project, id: WorktreeId, cx: &App) -> Self {
        Self {
            id,
            tree: project.worktree_for_id(id, cx).map(|tree| tree.entity_id()),
            access: TrustedWorktrees::try_get_global(cx).and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), id, cx)
            }),
        }
    }
}

/// A chooser can outlive both the settings it lists and a revoked trust grant.
#[derive(Clone)]
pub struct TaskSourceSnapshot {
    store: EntityId,
    revision: Option<(EntityId, u64)>,
    roots: Vec<TaskRoot>,
}

impl TaskSourceSnapshot {
    pub fn capture(project: &Project, cx: &App) -> Self {
        Self {
            store: project.worktree_store().entity_id(),
            revision: configuration_revision(project, cx),
            roots: project
                .visible_worktrees(cx)
                .map(|tree| TaskRoot::capture(project, tree.read(cx).id(), cx))
                .collect(),
        }
    }

    pub fn current(&self, project: &Project, tree: Option<WorktreeId>, cx: &App) -> bool {
        if self.store != project.worktree_store().entity_id()
            || project.is_read_only(cx)
            || project.is_via_collab()
            || project.is_shared()
            || self.revision != configuration_revision(project, cx)
        {
            return false;
        }
        let current_root = |tree| {
            let current = TaskRoot::capture(project, tree, cx);
            project
                .worktree_for_id(tree, cx)
                .is_some_and(|tree| tree.read(cx).is_visible())
                && self.roots.contains(&current)
                && (!project.is_local() || current.access.is_some())
        };
        match tree {
            Some(tree) => current_root(tree),
            None => {
                self.roots.len() == project.visible_worktrees(cx).count()
                    && self.roots.iter().all(|root| current_root(root.id))
            }
        }
    }
}

impl TaskLaunch {
    fn revoke(flag: &Arc<AtomicBool>, cx: &mut Context<Workspace>) {
        flag.store(true, Ordering::Release);
        let key = cx.entity_id();
        let control = cx
            .default_global::<TaskRuns>()
            .0
            .get_mut(&key)
            .and_then(|runs| {
                let run = runs
                    .iter_mut()
                    .find(|run| Arc::ptr_eq(&run.launch.0.revoked, flag))?;
                run.after_stop = None;
                (!run.stopping).then(|| run.control.clone())
            });
        if let Some(control) = control
            && control.can_stop(cx)
            && control.stop(cx)
            && let Some(run) = cx
                .default_global::<TaskRuns>()
                .0
                .get_mut(&key)
                .and_then(|runs| {
                    runs.iter_mut()
                        .find(|run| Arc::ptr_eq(&run.launch.0.revoked, flag))
                })
        {
            run.stopping = true;
        }
        cx.notify();
    }

    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        self.0.revoked.clone()
    }

    pub fn java_application(&self) -> Option<&PreparedJavaApplication> {
        self.1.as_ref().map(|launch| &launch.application)
    }

    fn new(
        workspace: &Workspace,
        source: &TaskSourceKind,
        task: &ResolvedTask,
        origin: Option<TaskDocument>,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let project = workspace.project().clone();
        let mut ids = HashSet::default();
        // The caret can be in a neighboring excerpt. The invoked source is
        // authoritative even for a task with no explicit working directory.
        ids.extend(
            origin
                .as_ref()
                .and_then(|origin| origin.path.as_ref().map(|path| path.worktree_id)),
        );
        if let TaskSourceKind::Worktree { id, .. } = source {
            ids.insert(*id);
        }
        let current = project.read(cx);
        if let Some(cwd) = &task.resolved.cwd {
            for tree in current.visible_worktrees(cx) {
                if cwd.starts_with(tree.read(cx).abs_path()) {
                    ids.insert(tree.read(cx).id());
                }
            }
        }
        if ids.is_empty()
            && let Some(path) = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
        {
            ids.insert(path.worktree_id);
        }
        if ids.is_empty() {
            ids.extend(current.visible_worktrees(cx).map(|tree| tree.read(cx).id()));
        }
        let document = if origin
            .as_ref()
            .is_some_and(|document| document.selection.is_some())
            || matches!(
                source,
                TaskSourceKind::Lsp { .. } | TaskSourceKind::Language { .. }
            ) {
            origin
                .or_else(|| {
                    let buffer =
                        current.get_open_buffer(&workspace.active_project_path(cx)?, cx)?;
                    Some(TaskDocument::capture(&buffer, cx))
                })
                .map(|document| (document, source.clone()))
        } else {
            None
        };
        Self::capture(
            workspace,
            ids,
            document,
            task.id.clone(),
            task.display_label().to_owned(),
            cx,
        )
    }

    fn capture(
        workspace: &Workspace,
        ids: HashSet<WorktreeId>,
        document: Option<(TaskDocument, TaskSourceKind)>,
        id: task::TaskId,
        label: String,
        cx: &mut Context<Workspace>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let project = workspace.project().clone();
        let owner = cx.weak_entity();
        let current = project.read(cx);
        let roots = ids
            .iter()
            .copied()
            .map(|id| TaskRoot::capture(current, id, cx))
            .collect();
        let revision = configuration_revision(current, cx);
        let store = current.worktree_store().entity_id();
        let revoked = Arc::new(AtomicBool::new(false));
        let mut subscriptions = Vec::new();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let revoked = revoked.clone();
            let ids = ids.clone();
            subscriptions.push(cx.subscribe(&trust, move |_, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, paths) = event
                    && owner.entity_id() == store
                    && (paths.is_empty()
                        || ids
                            .iter()
                            .any(|tree| paths.contains(&PathTrust::Worktree(*tree))))
                {
                    Self::revoke(&revoked, cx);
                }
            }));
        }
        subscriptions.push(cx.subscribe(&project, {
            let revoked = revoked.clone();
            move |_, _, event, cx| {
                if matches!(
                    event,
                    project::Event::RemoteIdChanged(_) | project::Event::Closed
                ) || matches!(event, project::Event::WorktreeRemoved(tree) if ids.contains(tree))
                {
                    Self::revoke(&revoked, cx);
                }
            }
        }));
        let key = owner.entity_id();
        subscriptions.push(cx.on_release({
            let revoked = revoked.clone();
            move |_, cx| {
                revoked.store(true, Ordering::Release);
                // A tab can still be held by a view during a window transfer.
                // Its application must not outlive the authorizing workspace.
                if let Some(runs) = cx.default_global::<TaskRuns>().0.remove(&key) {
                    for run in runs.into_iter().filter(|run| run.stop_on_release) {
                        run.launch.0.revoked.store(true, Ordering::Release);
                        if !run.stopping && run.control.can_stop(cx) {
                            run.control.stop(cx);
                        }
                    }
                }
            }
        }));
        Self(
            Rc::new(Launch {
                owner,
                project: project.downgrade(),
                store,
                roots,
                revision,
                document,
                revoked,
                _subscriptions: subscriptions,
                id,
                label,
                run_id: NEXT.fetch_add(1, Ordering::Relaxed),
            }),
            None,
        )
    }

    fn valid_owner(&self, project: &Project, cx: &App) -> bool {
        !self.0.revoked.load(Ordering::Acquire)
            && self.0.owner.upgrade().is_some()
            && project.worktree_store().entity_id() == self.0.store
            && !project.is_shared()
            && !project.is_via_collab()
            && !project.is_disconnected(cx)
            && self.0.roots.iter().all(|source| {
                source.tree.is_some()
                    && project
                        .worktree_for_id(source.id, cx)
                        .map(|tree| tree.entity_id())
                        == source.tree
            })
    }

    fn authorized(&self, project: &Project, cx: &mut App) -> bool {
        if !self.valid_owner(project, cx) {
            return false;
        }
        if !project.is_local() || self.0.roots.is_empty() {
            return true;
        }
        let store = project.worktree_store();
        TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
            trust.update(cx, |trust, cx| {
                self.0.roots.iter().all(|source| {
                    trust.can_trust(&store, source.id, cx)
                        && source.access.is_some()
                        && trust.worktree_trust_version(&store, source.id, cx) == source.access
                })
            })
        })
    }

    /// Recheck after a deferred terminal allocation as well as after saving.
    pub fn permits(&self, project: &Project, cx: &mut App) -> bool {
        self.authorized(project, cx)
            && self.1.as_ref().is_none_or(|launch| {
                self.0.owner.upgrade().is_some_and(|owner| {
                    let workspace = owner.read(cx);
                    workspace.owns_window_chrome()
                        && workspace.project.downgrade() == self.0.project
                        && (self.0.document.is_none()
                            || launch.active_item
                                == workspace.active_item(cx).map(|item| item.item_id()))
                })
            })
            && self.0.revision == configuration_revision(project, cx)
            && self
                .0
                .document
                .as_ref()
                .is_none_or(|(document, source)| document.current(project, source, cx))
    }

    pub fn started(&self, control: impl RunningTaskControl + 'static, cx: &mut App) {
        // The terminal may have been created between the last background
        // check and registration. Only this launch's exact handle is eligible.
        if self.0.revoked.load(Ordering::Acquire) {
            if control.can_stop(cx) {
                control.stop(cx);
            }
            return;
        }
        let Some(project) = self.0.project.upgrade() else {
            return;
        };
        if !project.read(cx).is_local()
            || !self.valid_owner(project.read(cx), cx)
            || !control.can_stop(cx)
        {
            return;
        }
        let key = self.0.owner.entity_id();
        let active = cx.default_global::<TaskRuns>().0.entry(key).or_default();
        if active
            .iter()
            .any(|run| run.launch.0.run_id == self.0.run_id)
        {
            return;
        }
        // The replacement may exit first, making a stopping run current again.
        // Roots come from a set, so compare membership independently of order.
        for run in active.iter_mut().filter(|run| run.after_stop.is_some()) {
            let previous = &run.launch.0;
            if previous.id == self.0.id
                && previous.project == self.0.project
                && previous.roots.len() == self.0.roots.len()
                && previous
                    .roots
                    .iter()
                    .all(|root| self.0.roots.contains(root))
            {
                run.after_stop = None;
            }
        }
        active.push(ActiveRun {
            // Stop and restart track the original identity, never the JVM inputs.
            launch: Self(self.0.clone(), None),
            control: Rc::new(control),
            stop_on_release: self.1.is_some(),
            stopping: false,
            after_stop: None,
        });
        cx.notify(key);
    }
}

fn current_template(
    project: &Project,
    source: &TaskSourceKind,
    task: &ResolvedTask,
    launch: &TaskLaunch,
    cx: &App,
) -> Task<bool> {
    let tree = match source {
        TaskSourceKind::Worktree { id, .. } => Some(*id),
        TaskSourceKind::AbsPath { .. } => None,
        TaskSourceKind::Lsp { .. } => {
            return Task::ready(
                launch
                    .0
                    .document
                    .as_ref()
                    .is_some_and(|(document, _)| document.current(project, source, cx)),
            );
        }
        _ => return Task::ready(true),
    };
    let Some(inventory) = project.task_store().read(cx).task_inventory() else {
        return Task::ready(false);
    };
    let templates = inventory.read(cx).list_tasks(None, None, tree, cx);
    let expected = (source.clone(), task.original_task().clone());
    cx.background_spawn(async move { templates.await.contains(&expected) })
}

impl Workspace {
    fn active_run<'a>(&self, cx: &'a App) -> Option<&'a ActiveRun> {
        cx.try_global::<TaskRuns>()?
            .0
            .get(&self.weak_self.entity_id())?
            .last()
    }

    pub fn running_task(&self, cx: &App) -> Option<RunningTask> {
        let run = self.active_run(cx)?;
        Some(RunningTask {
            id: run.launch.0.id.clone(),
            label: run.launch.0.label.clone(),
            run_id: run.launch.0.run_id,
            stopping: run.stopping,
            can_stop: !run.stopping
                && self.owns_window_chrome()
                && self.project.downgrade() == run.launch.0.project
                && run.control.can_stop(cx),
        })
    }

    pub fn stop_running_task(&mut self, run_id: u64, cx: &mut Context<Self>) -> bool {
        self.stop_task_instance(run_id, None, cx)
    }

    pub fn stop_running_task_then(
        &mut self,
        run_id: u64,
        cx: &mut Context<Self>,
        on_stopped: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
    ) -> bool {
        self.stop_task_instance(run_id, Some(Box::new(on_stopped)), cx)
    }

    fn stop_task_instance(
        &mut self,
        run_id: u64,
        restart: Option<AfterStop>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(run) = self.active_run(cx) else {
            return false;
        };
        if run.launch.0.run_id != run_id
            || run.stopping
            || !self.owns_window_chrome()
            || self.project.downgrade() != run.launch.0.project
        {
            return false;
        }
        let control = run.control.clone();
        let launch = run.launch.clone();
        let project = self.project.clone();
        // Ending an owned process remains safe after access is withdrawn.
        // Starting its replacement requires a fresh authorization.
        let allowed =
            restart.is_none() || project.update(cx, |project, cx| launch.permits(project, cx));
        if !allowed || !control.can_stop(cx) || !control.stop(cx) {
            return false;
        }
        let key = cx.entity_id();
        let Some(run) = cx
            .default_global::<TaskRuns>()
            .0
            .get_mut(&key)
            .and_then(|tasks| tasks.last_mut())
            .filter(|run| run.launch.0.run_id == run_id)
        else {
            return false;
        };
        run.stopping = true;
        run.after_stop = restart;
        cx.notify();
        true
    }

    fn finish_task_instance(
        &mut self,
        launch: &TaskLaunch,
        result: ScheduledTaskResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ScheduledTaskResult {
        let key = cx.entity_id();
        let runs = &mut cx.default_global::<TaskRuns>().0;
        let Some(active) = runs.get_mut(&key) else {
            return result;
        };
        let Some(index) = active
            .iter()
            .position(|run| run.launch.0.run_id == launch.0.run_id)
        else {
            return result;
        };
        let run = active.remove(index);
        let latest = index == active.len();
        if active.is_empty() {
            runs.remove(&key);
        }
        cx.notify();
        if latest
            && self.owns_window_chrome()
            && let Some(restart) = run.after_stop
            && self
                .project
                .update(cx, |project, cx| launch.permits(project, cx))
            && !run.control.can_stop(cx)
        {
            restart(self, window, cx);
        }
        if run.stopping {
            ScheduledTaskResult::Cancelled
        } else {
            result
        }
    }

    pub fn can_schedule_tasks(&self, cx: &App) -> bool {
        match self.project.read(cx).remote_connection_state(cx) {
            None | Some(ConnectionState::Connected) => true,
            Some(
                ConnectionState::Connecting
                | ConnectionState::Disconnected
                | ConnectionState::HeartbeatMissed
                | ConnectionState::Reconnecting,
            ) => {
                log::warn!("Cannot schedule tasks when disconnected from a remote host");
                false
            }
        }
    }

    pub fn run_java_application(
        &mut self,
        application: PreparedJavaApplication,
        origin: Option<(TaskDocument, TaskSourceKind)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<ExitStatus>>> {
        let Some(provider) = self.terminal_provider.as_ref() else {
            return Task::ready(Err(anyhow::anyhow!(ui::t("Task failed to start"))));
        };
        let tree = application.tree();
        let active_item = self.active_item(cx).map(|item| item.item_id());
        if !self.owns_window_chrome()
            || origin.as_ref().is_some_and(|(document, source)| {
                active_item.is_none()
                    || document
                        .path
                        .as_ref()
                        .is_none_or(|path| path.worktree_id != tree)
                    || !source.is_supported()
                    || matches!(source, TaskSourceKind::Worktree { id, .. } if *id != tree)
            })
        {
            return Task::ready(Err(anyhow::anyhow!(ui::t(
                "Task configuration or workspace access changed"
            ))));
        }
        let task = application.task();
        // The selected module owns this run, even when the active editor and
        // the working directory point elsewhere in a multi-root workspace.
        let launch = TaskLaunch::capture(
            self,
            HashSet::from_iter([tree]),
            origin,
            task.id.clone(),
            task.label.clone(),
            cx,
        );
        if let Err(error) = self.project.update(cx, |project, cx| {
            anyhow::ensure!(
                project.is_local()
                    && !project.is_read_only(cx)
                    && project
                        .worktree_for_id(tree, cx)
                        .is_some_and(|tree| tree.read(cx).is_visible())
                    && launch.permits(project, cx),
                ui::t("Task configuration or workspace access changed")
            );
            application.check(project, cx)
        }) {
            return Task::ready(Err(error));
        }
        let request = TaskLaunch(
            launch.0.clone(),
            Some(Rc::new(JavaLaunch {
                application,
                active_item,
            })),
        );
        let spawned = provider.spawn_tracked(task, request, window, cx);
        self.track_application(launch, spawned, window, cx)
    }

    fn track_application(
        &mut self,
        launch: TaskLaunch,
        spawned: Task<Option<Result<ExitStatus>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<ExitStatus>>> {
        use futures::future::{Either, select};

        // Dropping the caller's task cancels this run. Keep its sole completion
        // receiver alive until the process exits and its stop handle is removed.
        let (mut completion, outcome) = futures::channel::oneshot::channel();
        let monitor = cx.spawn_in(window, async move |workspace, cx| {
            let status = match select(spawned, completion.cancellation()).await {
                Either::Left((status, _)) => status,
                Either::Right((_, spawned)) => {
                    let revoked = launch.cancellation_flag();
                    revoked.store(true, Ordering::Release);
                    workspace
                        .update(cx, |_, cx| TaskLaunch::revoke(&revoked, cx))
                        .log_err();
                    spawned.await
                }
            }
            .transpose();
            let result = match &status {
                Ok(Some(exit)) if exit.success() => ScheduledTaskResult::Success,
                Ok(Some(_)) => ScheduledTaskResult::Failure,
                Ok(None) => ScheduledTaskResult::Cancelled,
                Err(_) => ScheduledTaskResult::SpawnFailed,
            };
            let finished = workspace.update_in(cx, |workspace, window, cx| {
                workspace.finish_task_instance(&launch, result, window, cx)
            });
            let response = match (finished, status) {
                (Err(error), _) | (_, Err(error)) => Err(error),
                (Ok(ScheduledTaskResult::Cancelled), _) => Ok(None),
                (_, _) if launch.0.revoked.load(Ordering::Acquire) => Ok(None),
                (_, status) => status,
            };
            if completion.send(response).is_err() {
                log::debug!("Java application waiter cancelled");
            }
        });
        self.scheduled_tasks.push(monitor);
        cx.spawn(async move |_, _| outcome.await?)
    }

    pub fn schedule_task(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        task_to_resolve: &TaskTemplate,
        task_cx: &TaskContext,
        omit_history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_schedule_tasks(cx) {
            return;
        }

        if let Some(spawn_in_terminal) =
            task_to_resolve.resolve_task(&task_source_kind.to_id_base(), task_cx)
        {
            self.schedule_resolved_task(
                task_source_kind,
                spawn_in_terminal,
                omit_history,
                window,
                cx,
            );
        }
    }

    pub fn schedule_resolved_task(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        self.schedule_resolved_task_internal(
            task_source_kind,
            resolved_task,
            omit_history,
            None,
            None,
            window,
            cx,
        );
    }

    pub fn schedule_resolved_task_with_completion(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        on_complete: impl FnOnce(ScheduledTaskResult, &mut AsyncWindowContext) + 'static,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        self.schedule_resolved_task_internal(
            task_source_kind,
            resolved_task,
            omit_history,
            None,
            Some(Box::new(on_complete)),
            window,
            cx,
        );
    }

    /// Carry the document’s worktree through task preparation and launch.
    pub fn schedule_buffer_task(
        &mut self,
        buffer: &Entity<Buffer>,
        source: TaskSourceKind,
        task: ResolvedTask,
        on_complete: impl FnOnce(ScheduledTaskResult, &mut AsyncWindowContext) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.schedule_resolved_task_internal(
            source,
            task,
            false,
            Some(TaskDocument::capture(buffer, cx)),
            Some(Box::new(on_complete)),
            window,
            cx,
        );
    }

    /// Keep the originating selection valid while saving and preparing the terminal.
    pub fn schedule_selected_task(
        &mut self,
        document: TaskDocument,
        source: TaskSourceKind,
        task: ResolvedTask,
        omit_history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.schedule_resolved_task_internal(
            source,
            task,
            omit_history,
            Some(document),
            None,
            window,
            cx,
        );
    }

    fn schedule_resolved_task_internal(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        origin: Option<TaskDocument>,
        on_complete: Option<TaskCompletionHandler>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if self.terminal_provider.is_none() {
            if !omit_history {
                self.remember_task(task_source_kind, resolved_task, cx);
            }
            if let Some(on_complete) = on_complete {
                cx.spawn_in(window, async move |_, cx| {
                    on_complete(ScheduledTaskResult::Cancelled, cx)
                })
                .detach();
            }
            return;
        }
        let requires_active_item = resolved_task.resolved.save == SaveStrategy::Current
            || origin
                .as_ref()
                .is_some_and(|document| document.selection.is_some());
        let launch = TaskLaunch::new(self, &task_source_kind, &resolved_task, origin, cx);
        let template = current_template(
            self.project.read(cx),
            &task_source_kind,
            &resolved_task,
            &launch,
            cx,
        );
        let save = resolved_task.resolved.save;
        let item = self.active_item(cx).map(|item| item.item_id());
        let task = cx.spawn_in(window, async move |workspace, cx| {
            let result = async {
                let exists = template.await;
                let can_run = |workspace: &mut Workspace, cx: &mut Context<Workspace>| {
                    let allowed = exists
                        && workspace.owns_window_chrome()
                        && workspace.can_schedule_tasks(cx)
                        && (!requires_active_item
                            || item == workspace.active_item(cx).map(|item| item.item_id()))
                        && workspace
                            .project
                            .update(cx, |project, cx| launch.permits(project, cx));
                    if !allowed {
                        workspace.show_toast(
                            Toast::new(
                                NotificationId::unique::<ResolvedTask>(),
                                ui::t("Task configuration or workspace access changed"),
                            ),
                            cx,
                        );
                    }
                    allowed
                };
                if !workspace.update(cx, can_run)?
                    || !Self::save_task_inputs(&workspace, save, cx).await?
                {
                    return Ok(None);
                }
                let spawned = workspace.update_in(cx, |workspace, window, cx| {
                    if !can_run(workspace, cx) {
                        return None;
                    }
                    let task = resolved_task.resolved.clone();
                    if !omit_history {
                        workspace.remember_task(task_source_kind, resolved_task, cx);
                    }
                    let provider = workspace.terminal_provider.as_ref()?;
                    Some(provider.spawn_tracked(task, launch.clone(), window, cx))
                })?;
                let Some(spawned) = spawned else {
                    return Ok(None);
                };
                spawned.await.transpose()
            }
            .await;
            let result = match result {
                Ok(Some(status)) if status.success() => ScheduledTaskResult::Success,
                Ok(Some(_)) => ScheduledTaskResult::Failure,
                Ok(None) => ScheduledTaskResult::Cancelled,
                Err(error) => {
                    if let Some(workspace) = workspace.upgrade() {
                        workspace.update(cx, |workspace, cx| {
                            let id = NotificationId::unique::<ResolvedTask>();
                            let label = ui::t("Task failed to start");
                            workspace.show_toast(Toast::new(id, format!("{label}: {error}")), cx);
                        });
                    }
                    ScheduledTaskResult::SpawnFailed
                }
            };
            let result = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.finish_task_instance(&launch, result, window, cx)
                })
                .unwrap_or(ScheduledTaskResult::Cancelled);
            if let Some(on_complete) = on_complete {
                on_complete(result, cx);
            }
        });
        self.scheduled_tasks.push(task);
    }

    fn remember_task(&self, source: TaskSourceKind, task: ResolvedTask, cx: &mut App) {
        if let Some(provider) = self.debugger_provider.as_ref() {
            provider.task_scheduled(cx);
        }
        let inventory = self
            .project
            .read(cx)
            .task_store()
            .read(cx)
            .task_inventory()
            .cloned();
        if let Some(inventory) = inventory {
            inventory.update(cx, |inventory, _| inventory.task_scheduled(source, task));
        }
    }

    async fn save_task_inputs(
        workspace: &WeakEntity<Self>,
        strategy: SaveStrategy,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        match strategy {
            SaveStrategy::All => {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.save_all_internal(SaveIntent::SaveAll, true, window, cx)
                    })?
                    .await
            }
            SaveStrategy::Current => {
                let (project, pane, item) = workspace.read_with(cx, |workspace, cx| {
                    (
                        workspace.project.clone(),
                        workspace.active_pane().clone(),
                        workspace.active_item(cx),
                    )
                })?;
                if let Some(item) = item {
                    Pane::save_item(project, pane, item.as_ref(), SaveIntent::SaveAll, cx).await
                } else {
                    Ok(true)
                }
            }
            SaveStrategy::None => Ok(true),
        }
    }

    pub async fn save_for_task(
        workspace: &WeakEntity<Self>,
        save_strategy: SaveStrategy,
        cx: &mut AsyncWindowContext,
    ) {
        Self::save_task_inputs(workspace, save_strategy, cx)
            .await
            .log_err();
    }

    pub fn start_debug_session(
        &mut self,
        scenario: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(provider) = self.debugger_provider.as_mut() {
            provider.start_session(
                scenario,
                task_context,
                active_buffer,
                worktree_id,
                window,
                cx,
            )
        }
    }

    pub fn spawn_in_terminal(
        self: &mut Workspace,
        spawn_in_terminal: SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Option<Result<ExitStatus>>> {
        if let Some(terminal_provider) = self.terminal_provider.as_ref() {
            terminal_provider.spawn(spawn_in_terminal, window, cx)
        } else {
            Task::ready(None)
        }
    }

    pub fn run_create_worktree_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project().clone();
        let hooks = HashSet::from_iter([TaskHook::CreateWorktree]);
        let worktree_store = project.read(cx).worktree_store();
        let mut worktrees: Vec<_> = project.read(cx).worktrees(cx).collect();
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            worktrees.retain(|worktree| {
                let worktree_id = worktree.read(cx).id();
                trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
                })
            });
        }

        let worktree_tasks: Vec<(WorktreeId, TaskContext, Vec<TaskTemplate>)> = {
            let project = project.read(cx);
            let task_store = project.task_store();
            let Some(inventory) = task_store.read(cx).task_inventory().cloned() else {
                return;
            };

            let git_store = project.git_store().read(cx);

            let mut worktree_tasks = Vec::new();
            for worktree in worktrees {
                let worktree = worktree.read(cx);
                let worktree_id = worktree.id();
                let worktree_abs_path = worktree.abs_path();

                let templates: Vec<TaskTemplate> = inventory
                    .read(cx)
                    .templates_with_hooks(&hooks, worktree_id)
                    .into_iter()
                    .map(|(_, template)| template)
                    .collect();

                if templates.is_empty() {
                    continue;
                }

                let mut task_variables = TaskVariables::default();
                task_variables.insert(
                    VariableName::WorktreeRoot,
                    worktree_abs_path.to_string_lossy().into_owned(),
                );

                if let Some(path) = git_store.original_repo_path_for_worktree(worktree_id, cx) {
                    task_variables.insert(
                        VariableName::MainGitWorktree,
                        path.to_string_lossy().into_owned(),
                    );
                }

                let task_context = TaskContext {
                    cwd: Some(worktree_abs_path.to_path_buf()),
                    task_variables,
                    project_env: Default::default(),
                };

                worktree_tasks.push((worktree_id, task_context, templates));
            }
            worktree_tasks
        };

        if worktree_tasks.is_empty() {
            return;
        }

        let task = cx.spawn_in(window, async move |workspace, cx| {
            let mut tasks = Vec::new();
            for (worktree_id, task_context, templates) in worktree_tasks {
                let id_base = format!("worktree_setup_{worktree_id}");

                tasks.push(cx.spawn({
                    let workspace = workspace.clone();
                    async move |cx| {
                        for task_template in templates {
                            let Some(resolved) =
                                task_template.resolve_task(&id_base, &task_context)
                            else {
                                continue;
                            };

                            let status = workspace.update_in(cx, |workspace, window, cx| {
                                workspace.spawn_in_terminal(resolved.resolved, window, cx)
                            })?;

                            if let Some(result) = status.await {
                                match result {
                                    Ok(exit_status) if !exit_status.success() => {
                                        log::error!(
                                            "Git worktree setup task failed with status: {:?}",
                                            exit_status.code()
                                        );
                                        break;
                                    }
                                    Err(error) => {
                                        log::error!("Git worktree setup task error: {error:#}");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        anyhow::Ok(())
                    }
                }));
            }

            futures::future::join_all(tasks).await;
            anyhow::Ok(())
        });
        task.detach_and_log_err(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TerminalProvider,
        item::test::{TestItem, TestProjectItem},
        register_serializable_item,
    };
    use gpui::{App, TestAppContext};
    use parking_lot::Mutex;
    use project::{
        FakeFs, Project, TaskSourceKind,
        trusted_worktrees::{self, PathTrust},
    };
    use serde_json::json;
    use std::cell::Cell;
    use task::TaskTemplate;

    struct Fixture {
        workspace: Entity<Workspace>,
        item: Entity<TestItem>,
        task: ResolvedTask,
        dirty_before_spawn: Arc<Mutex<Option<bool>>>,
    }

    struct SimulatedTask {
        running: Rc<Cell<bool>>,
        complete: futures::channel::oneshot::Sender<()>,
    }

    #[derive(Clone, Default)]
    struct ControlledProvider(Rc<std::cell::RefCell<Vec<SimulatedTask>>>);

    struct Control(Rc<Cell<bool>>);

    impl RunningTaskControl for Control {
        fn can_stop(&self, _: &App) -> bool {
            self.0.get()
        }

        fn stop(&self, _: &mut App) -> bool {
            self.0.replace(false)
        }
    }

    impl TerminalProvider for ControlledProvider {
        fn spawn(
            &self,
            _: SpawnInTerminal,
            _: &mut Window,
            _: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            Task::ready(None)
        }

        fn spawn_tracked(
            &self,
            _: SpawnInTerminal,
            launch: TaskLaunch,
            _: &mut Window,
            cx: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            let (complete, ended) = futures::channel::oneshot::channel();
            let running = Rc::new(Cell::new(true));
            launch.started(Control(running.clone()), cx);
            self.0.borrow_mut().push(SimulatedTask {
                running: running.clone(),
                complete,
            });
            cx.spawn(async move |_| {
                ended.await.ok()?;
                running.set(false);
                Some(Ok(ExitStatus::default()))
            })
        }
    }

    fn launch_controlled(fixture: &Fixture, cx: &mut gpui::VisualTestContext) -> RunningTask {
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task.clone(),
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        fixture
            .workspace
            .read_with(cx, |workspace, cx| workspace.running_task(cx))
            .expect("live task")
    }

    #[gpui::test]
    async fn task_run_language_provider_must_still_own_the_document(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        let project = fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone());
            workspace.project().clone()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer("/root/file.txt", cx)
            })
            .await
            .expect("document");
        let language = || {
            Arc::new(
                language::Language::new(
                    language::LanguageConfig {
                        name: "Test Tasks".into(),
                        ..Default::default()
                    },
                    None,
                )
                .with_context_provider(Some(Arc::new(
                    project::task_inventory::ContextProviderWithTasks::new(task::TaskTemplates(
                        vec![fixture.task.original_task().clone()],
                    )),
                ))),
            )
        };
        buffer.update(cx, |buffer, cx| buffer.set_language(Some(language()), cx));
        for replace in [true, false] {
            fixture.workspace.update_in(cx, |workspace, window, cx| {
                workspace.schedule_buffer_task(
                    &buffer,
                    TaskSourceKind::Language {
                        name: "Test Tasks".into(),
                    },
                    fixture.task.clone(),
                    |_, _| {},
                    window,
                    cx,
                );
                if replace {
                    buffer.update(cx, |buffer, cx| buffer.set_language(Some(language()), cx));
                }
            });
            cx.run_until_parked();
            assert_eq!(
                provider.0.borrow().len(),
                usize::from(!replace),
                "provider replaced={replace}"
            );
        }
    }

    #[gpui::test]
    async fn task_run_rejects_a_replaced_language_server_and_an_edited_document(
        cx: &mut TestAppContext,
    ) {
        use futures::StreamExt as _;
        use language::{
            ContextProvider, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher,
        };
        use lsp::LanguageServerName;

        struct TestTasks;
        impl ContextProvider for TestTasks {
            fn lsp_task_source(&self) -> Option<LanguageServerName> {
                Some(LanguageServerName::new_static("fake-tasks"))
            }
        }
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        let project = fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone());
            workspace.project().clone()
        });
        let mut servers = project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(
                Language::new(
                    LanguageConfig {
                        name: "Test Tasks".into(),
                        matcher: Arc::new(LanguageMatcher {
                            path_suffixes: vec!["txt".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                )
                .with_context_provider(Some(Arc::new(TestTasks))),
            ));
            project.languages().register_fake_lsp(
                "Test Tasks",
                FakeLspAdapter {
                    name: "fake-tasks",
                    ..Default::default()
                },
            )
        });
        let (buffer, _registration) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp("/root/file.txt", cx)
            })
            .await
            .expect("task document");
        let _first = servers.next().await.expect("first fake server");
        cx.run_until_parked();
        let current_source = |cx: &mut gpui::VisualTestContext| {
            project.read_with(cx, |project, cx| TaskSourceKind::Lsp {
                language_name: "Test Tasks".into(),
                server: project
                    .language_server_id_for_name(
                        buffer.read(cx),
                        &TestTasks.lsp_task_source().expect("source"),
                        cx,
                    )
                    .expect("registered server"),
            })
        };
        let first = current_source(cx);
        project.update(cx, |project, cx| {
            project.restart_language_servers_for_buffers(
                vec![buffer.clone()],
                Default::default(),
                cx,
            );
        });
        let _second = servers.next().await.expect("second fake server");
        cx.run_until_parked();
        let second = current_source(cx);
        assert_ne!(first, second);
        let schedule = |source, edit, cx: &mut gpui::VisualTestContext| {
            fixture.workspace.update_in(cx, |workspace, window, cx| {
                workspace.schedule_buffer_task(
                    &buffer,
                    source,
                    fixture.task.clone(),
                    |_, _| {},
                    window,
                    cx,
                );
                if edit {
                    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "changed")], None, cx));
                }
            });
            cx.run_until_parked();
        };
        schedule(first, false, cx);
        assert!(provider.0.borrow().is_empty(), "previous server");
        schedule(second.clone(), true, cx);
        assert!(provider.0.borrow().is_empty(), "previous document");
        schedule(second, false, cx);
        assert_eq!(provider.0.borrow().len(), 1, "current server and document");
    }

    #[gpui::test]
    async fn application_stop_and_cancel_only_affect_their_own_run(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        let start = |cx: &mut gpui::VisualTestContext| {
            fixture.workspace.update_in(cx, |workspace, window, cx| {
                let metadata = SpawnInTerminal {
                    id: task::TaskId("application".into()),
                    label: "App".into(),
                    ..Default::default()
                };
                let tree = workspace
                    .visible_worktrees(cx)
                    .next()
                    .expect("root")
                    .read(cx)
                    .id();
                let launch = TaskLaunch::capture(
                    workspace,
                    HashSet::from_iter([tree]),
                    None,
                    metadata.id.clone(),
                    metadata.label.clone(),
                    cx,
                );
                assert!(
                    launch.java_application().is_none(),
                    "metadata cannot authorize execution"
                );
                let spawned = provider.spawn_tracked(metadata, launch.clone(), window, cx);
                workspace.track_application(launch, spawned, window, cx)
            })
        };
        let first = start(cx);
        let second = start(cx);
        cx.run_until_parked();
        let latest = fixture.workspace.read_with(cx, |workspace, cx| {
            workspace.running_task(cx).expect("active application")
        });
        assert_eq!(latest.label, "App");
        drop(first);
        cx.run_until_parked();
        let first = provider.0.borrow_mut().remove(0);
        assert!(!first.running.get());
        first.complete.send(()).expect("finish cancelled run");
        cx.run_until_parked();
        fixture.workspace.update(cx, |workspace, cx| {
            assert_eq!(workspace.running_task(cx), Some(latest.clone()));
            assert!(workspace.stop_running_task(latest.run_id, cx));
        });
        let second_run = provider.0.borrow_mut().pop().expect("second run");
        assert!(!second_run.running.get());
        second_run.complete.send(()).expect("finish stopped run");
        assert!(second.await.expect("cancelled status").is_none());
        fixture.workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.running_task(cx).is_none());
            let inventory = workspace
                .project()
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .expect("inventory")
                .clone();
            assert!(inventory.read(cx).last_scheduled_task(None).is_none());
        });
    }

    #[gpui::test]
    async fn task_run_stops_only_the_current_instance_and_restarts_after_exit(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone())
        });
        let first = launch_controlled(&fixture, cx);
        let second = launch_controlled(&fixture, cx);
        assert_eq!(first.id, second.id);
        assert_ne!(first.run_id, second.run_id);
        assert!(second.can_stop);
        let resumed = Rc::new(Cell::new(false));
        fixture.workspace.update(cx, |workspace, cx| {
            assert!(!workspace.stop_running_task(first.run_id, cx));
            let resumed = resumed.clone();
            assert!(
                workspace
                    .stop_running_task_then(second.run_id, cx, move |_, _, _| resumed.set(true))
            );
            assert!(!workspace.stop_running_task(second.run_id, cx));
            let task = workspace.running_task(cx).expect("pending stop");
            assert!(task.stopping && !task.can_stop);
        });
        assert!(!resumed.get());
        let latest = provider.0.borrow_mut().pop().expect("second");
        assert!(!latest.running.get());
        assert!(provider.0.borrow().first().expect("first").running.get());
        latest.complete.send(()).expect("complete second");
        cx.run_until_parked();
        assert!(resumed.get());
        assert_eq!(
            fixture
                .workspace
                .read_with(cx, |workspace, cx| workspace.running_task(cx)),
            Some(first)
        );
        provider
            .0
            .borrow_mut()
            .pop()
            .expect("first")
            .complete
            .send(())
            .expect("complete first");
        cx.run_until_parked();
        assert!(
            fixture
                .workspace
                .read_with(cx, |workspace, cx| workspace.running_task(cx))
                .is_none()
        );
    }

    #[gpui::test]
    async fn task_run_new_registration_supersedes_restart_even_if_it_finishes_first(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone());
        });
        let first = launch_controlled(&fixture, cx);
        fixture.workspace.update(cx, |workspace, cx| {
            let task = fixture.task.clone();
            assert!(workspace.stop_running_task_then(
                first.run_id,
                cx,
                move |workspace, window, cx| {
                    workspace.schedule_resolved_task(
                        TaskSourceKind::UserInput,
                        task,
                        false,
                        window,
                        cx,
                    );
                }
            ));
        });
        let second = launch_controlled(&fixture, cx);
        assert_eq!(first.id, second.id);
        assert_ne!(first.run_id, second.run_id);
        let newer = provider.0.borrow_mut().pop().expect("new run");
        assert!(newer.running.get(), "the replacement must be left running");
        newer.complete.send(()).expect("new run exits first");
        cx.run_until_parked();
        fixture.workspace.read_with(cx, |workspace, cx| {
            let waiting = workspace
                .running_task(cx)
                .expect("older run still stopping");
            assert_eq!(waiting.run_id, first.run_id);
            assert!(waiting.stopping && !waiting.can_stop);
        });
        let older = provider.0.borrow_mut().pop().expect("original run");
        assert!(!older.running.get());
        older.complete.send(()).expect("original exits last");
        cx.run_until_parked();
        assert!(
            provider.0.borrow().is_empty(),
            "stale restart launched a third run"
        );
        fixture.workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.running_task(cx).is_none());
        });
    }

    #[gpui::test]
    async fn task_run_different_task_or_worktree_keeps_explicit_restart(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        let project = fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone());
            workspace.project().clone()
        });
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_tree("/other", json!({})).await;
        let other = project
            .update(cx, |project, cx| {
                project.create_worktree("/other", true, cx)
            })
            .await
            .expect("other worktree");
        project.update(cx, |project, cx| {
            let tree = other.read(cx).id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &project.worktree_store(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        let different_task = TaskTemplate {
            label: "different".into(),
            command: "echo".into(),
            ..Default::default()
        }
        .resolve_task("test", &TaskContext::default())
        .expect("another task");
        assert_ne!(different_task.id, fixture.task.id);
        let mut other_tree = fixture.task.clone();
        other_tree.resolved.cwd = Some("/other".into());
        for (case, task, newer_exits_first) in [
            ("different task", different_task.clone(), true),
            ("other tree", other_tree, true),
            ("newer run still active", different_task, false),
        ] {
            let original = launch_controlled(&fixture, cx);
            let resumed = Rc::new(Cell::new(false));
            fixture.workspace.update_in(cx, |workspace, window, cx| {
                let resumed = resumed.clone();
                assert!(
                    workspace.stop_running_task_then(original.run_id, cx, move |_, _, _| resumed
                        .set(true))
                );
                workspace.schedule_resolved_task(
                    TaskSourceKind::UserInput,
                    task,
                    false,
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            let newer = provider.0.borrow_mut().pop().expect("unrelated run");
            assert!(newer.running.get(), "{case}");
            let older = provider.0.borrow_mut().pop().expect("original run");
            let (first, last) = if newer_exits_first {
                (newer, older)
            } else {
                (older, newer)
            };
            first.complete.send(()).expect("first exit");
            cx.run_until_parked();
            assert!(!resumed.get(), "{case}");
            assert_eq!(last.running.get(), !newer_exits_first, "{case}");
            last.complete.send(()).expect("last exit");
            cx.run_until_parked();
            assert_eq!(resumed.get(), newer_exits_first, "{case}");
        }
    }

    #[gpui::test]
    async fn task_run_rejected_or_other_workspace_launch_keeps_pending_restart(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone());
        });
        let original = launch_controlled(&fixture, cx);
        let resumed = Rc::new(Cell::new(false));
        let (project, state) = fixture.workspace.update(cx, |workspace, cx| {
            let resumed = resumed.clone();
            assert!(
                workspace
                    .stop_running_task_then(original.run_id, cx, move |_, _, _| resumed.set(true))
            );
            let launch = |cx: &mut Context<Workspace>| {
                TaskLaunch::new(
                    workspace,
                    &TaskSourceKind::UserInput,
                    &fixture.task,
                    None,
                    cx,
                )
            };
            launch(cx).started(Control(Rc::new(Cell::new(false))), cx);
            let cancelled = launch(cx);
            cancelled.cancellation_flag().store(true, Ordering::Release);
            let late = Rc::new(Cell::new(true));
            cancelled.started(Control(late.clone()), cx);
            assert!(!late.get());
            (workspace.project().clone(), workspace.app_state.clone())
        });
        let other = cx.update(|window, cx| {
            cx.new(|cx| Workspace::new(Default::default(), project, state, window, cx))
        });
        let other_live = Rc::new(Cell::new(true));
        other.update(cx, |workspace, cx| {
            let launch = TaskLaunch::new(
                workspace,
                &TaskSourceKind::UserInput,
                &fixture.task,
                None,
                cx,
            );
            launch.started(Control(other_live.clone()), cx);
            assert!(workspace.running_task(cx).is_some());
        });
        assert!(!resumed.get());
        provider
            .0
            .borrow_mut()
            .pop()
            .expect("original")
            .complete
            .send(())
            .expect("exit");
        cx.run_until_parked();
        assert!(resumed.get());
        assert!(other_live.get());
    }

    #[gpui::test]
    async fn task_run_rejects_another_workspace_and_a_changed_restart_target(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone())
        });
        let current = launch_controlled(&fixture, cx);
        let project = fixture
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        let state = fixture
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state.clone());
        let other = cx.update(|window, cx| {
            cx.new(|cx| Workspace::new(Default::default(), project.clone(), state, window, cx))
        });
        other.update(cx, |other, cx| {
            assert!(other.running_task(cx).is_none());
            assert!(!other.stop_running_task(current.run_id, cx));
        });
        let resumed = Rc::new(Cell::new(false));
        fixture.workspace.update(cx, |workspace, cx| {
            let resumed = resumed.clone();
            assert!(
                workspace
                    .stop_running_task_then(current.run_id, cx, move |_, _, _| resumed.set(true))
            );
            let inventory = project
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .expect("inventory")
                .clone();
            inventory.update(cx, |inventory, _| {
                inventory
                    .update_file_based_tasks(
                        project::task_store::TaskSettingsLocation::Global(std::path::Path::new(
                            "tasks.json",
                        )),
                        Some("[]"),
                    )
                    .expect("settings change");
            });
        });
        provider
            .0
            .borrow_mut()
            .pop()
            .expect("current")
            .complete
            .send(())
            .expect("complete");
        cx.run_until_parked();
        assert!(!resumed.get());
        assert!(
            fixture
                .workspace
                .read_with(cx, |workspace, cx| workspace.running_task(cx))
                .is_none()
        );
    }

    #[gpui::test]
    async fn task_run_late_registration_cannot_revive_after_retrust(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let project = fixture
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_tree("/other", json!({})).await;
        let other = project
            .update(cx, |project, cx| {
                project.create_worktree("/other", true, cx)
            })
            .await
            .expect("neighbor");
        let (store, trust, tree) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
                project
                    .find_project_path("/root/file.txt", cx)
                    .expect("root")
                    .worktree_id,
            )
        });
        let other_id = other.read_with(cx, |tree, _| tree.id());
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(other_id)].into_iter().collect(),
                cx,
            )
        });
        let mut neighbor = fixture.task.clone();
        neighbor.resolved.cwd = Some("/other".into());
        let live = Rc::new(Cell::new(true));
        let launch = fixture.workspace.update(cx, |workspace, cx| {
            let neighbor =
                TaskLaunch::new(workspace, &TaskSourceKind::UserInput, &neighbor, None, cx);
            neighbor.started(Control(live.clone()), cx);
            TaskLaunch::new(
                workspace,
                &TaskSourceKind::UserInput,
                &fixture.task,
                None,
                cx,
            )
        });
        let flag = launch.cancellation_flag();
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(flag.load(Ordering::Acquire));
        let late = Rc::new(Cell::new(true));
        cx.update(|_, cx| launch.started(Control(late.clone()), cx));
        assert!(!late.get());
        assert!(live.get(), "another worktree's task was stopped");
    }

    #[gpui::test]
    async fn task_run_revocation_stops_its_instance_and_blocks_restart(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let provider = ControlledProvider::default();
        fixture.workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone())
        });
        let run = launch_controlled(&fixture, cx);
        let (tree, store, trust) = fixture.workspace.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            (
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("tree")
                    .read(cx)
                    .id(),
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(!provider.0.borrow().first().expect("task").running.get());
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        cx.run_until_parked();
        fixture.workspace.update(cx, |workspace, cx| {
            assert!(
                !workspace.stop_running_task_then(run.run_id, cx, |_, _, _| panic!(
                    "revoked task restarted"
                ))
            );
        });
        provider
            .0
            .borrow_mut()
            .pop()
            .expect("task")
            .complete
            .send(())
            .expect("exit");
        cx.run_until_parked();
        assert!(
            fixture
                .workspace
                .read_with(cx, |workspace, cx| workspace.running_task(cx))
                .is_none()
        );
    }

    #[gpui::test]
    async fn task_run_cannot_launch_a_removed_configuration(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            let tree = workspace
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .expect("tree");
            let kind = TaskSourceKind::Worktree {
                id: tree.read(cx).id(),
                directory_in_worktree: util::rel_path::RelPath::from_unix_str(".zed")
                    .expect("config")
                    .into(),
                id_base: "local worktree tasks".into(),
            };
            workspace.schedule_resolved_task(kind, fixture.task, false, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(*fixture.dirty_before_spawn.lock(), None);
        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn task_run_rechecks_trust_before_spawning(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
            let project = workspace.project().read(cx);
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            let store = project.worktree_store().downgrade();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx);
                });
        });
        cx.run_until_parked();
        assert_eq!(*fixture.dirty_before_spawn.lock(), None);
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_all(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::All).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(false));
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_current(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        // Add a second inactive dirty item
        let inactive = add_test_item(&fixture.workspace, "file2.txt", false, cx);
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        // The active item (fixture.item) should be saved
        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(false));
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
        // The inactive item should not be saved
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_none(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(true));
        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_with_completion_reports_success(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let task_result = Arc::new(Mutex::new(None));
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task_with_completion(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                {
                    let task_result = task_result.clone();
                    move |result, _| {
                        *task_result.lock() = Some(result);
                    }
                },
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*task_result.lock(), Some(ScheduledTaskResult::Success));
    }

    async fn create_fixture(
        cx: &mut TestAppContext,
        save_strategy: SaveStrategy,
    ) -> (Fixture, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            trusted_worktrees::init(Default::default(), cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            register_serializable_item::<TestItem>(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "file.txt": "dirty" }))
            .await;
        let project = Project::test_with_worktree_trust(fs.clone(), ["/root".as_ref()], cx).await;
        project.update(cx, |project, cx| {
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &project.worktree_store(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Add a dirty item to the workspace
        let item = add_test_item(&workspace, "file.txt", true, cx);

        let template = TaskTemplate {
            label: "test".to_string(),
            command: "echo".to_string(),
            save: save_strategy,
            ..Default::default()
        };
        let task = template
            .resolve_task("test", &task::TaskContext::default())
            .unwrap();
        let dirty_before_spawn: Arc<Mutex<Option<bool>>> = Arc::default();
        let terminal_provider = Box::new(TestTerminalProvider {
            item: item.clone(),
            dirty_before_spawn: dirty_before_spawn.clone(),
        });
        workspace.update(cx, |workspace, _| {
            workspace.terminal_provider = Some(terminal_provider);
        });
        let fixture = Fixture {
            workspace,
            item,
            task,
            dirty_before_spawn,
        };
        (fixture, cx)
    }

    fn add_test_item(
        workspace: &Entity<Workspace>,
        name: &str,
        active: bool,
        cx: &mut gpui::VisualTestContext,
    ) -> Entity<TestItem> {
        let tree = workspace.read_with(cx, |workspace, cx| {
            workspace
                .visible_worktrees(cx)
                .next()
                .expect("project root")
                .read(cx)
                .id()
        });
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_project_items(&[TestProjectItem::new_in_worktree(1, name, tree, cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.add_item(pane, Box::new(item.clone()), None, true, active, window, cx);
        });
        item
    }

    #[gpui::test]
    async fn test_save_for_task_all(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::All).await;
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::All, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_save_for_task_none(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::None, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_save_for_task_current(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        let inactive = add_test_item(&fixture.workspace, "file2.txt", false, cx);
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::Current, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
    }

    struct TestTerminalProvider {
        item: Entity<TestItem>,
        dirty_before_spawn: Arc<Mutex<Option<bool>>>,
    }

    impl TerminalProvider for TestTerminalProvider {
        fn spawn(
            &self,
            _task: task::SpawnInTerminal,
            _window: &mut ui::Window,
            cx: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            *self.dirty_before_spawn.lock() = Some(cx.read_entity(&self.item, |e, _| e.is_dirty));
            Task::ready(Some(Ok(ExitStatus::default())))
        }
    }
}
