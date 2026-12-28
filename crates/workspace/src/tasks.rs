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
    Project, TaskSourceKind, WorktreeId,
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
use remote::ConnectionState;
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
pub struct TaskLaunch(Rc<Launch>);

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
    revoked: Arc<AtomicBool>,
    _subscriptions: Vec<Subscription>,
    id: task::TaskId,
    label: String,
    run_id: u64,
}

struct ActiveRun {
    launch: TaskLaunch,
    control: Rc<dyn RunningTaskControl>,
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

    fn new(
        workspace: &Workspace,
        source: &TaskSourceKind,
        task: &ResolvedTask,
        origin: Option<WorktreeId>,
        cx: &mut Context<Workspace>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let project = workspace.project().clone();
        let owner = cx.weak_entity();
        let mut ids = HashSet::default();
        // The caret can be in a neighboring excerpt. The invoked source is
        // authoritative even for a task with no explicit working directory.
        ids.extend(origin);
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
        let trust = TrustedWorktrees::try_get_global(cx);
        let roots = ids
            .iter()
            .copied()
            .map(|id| TaskRoot {
                id,
                tree: current.worktree_for_id(id, cx).map(|tree| tree.entity_id()),
                access: trust.as_ref().and_then(|trust| {
                    trust
                        .read(cx)
                        .worktree_trust_version(&current.worktree_store(), id, cx)
                }),
            })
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
                cx.default_global::<TaskRuns>().0.remove(&key);
            }
        }));
        Self(Rc::new(Launch {
            owner,
            project: project.downgrade(),
            store,
            roots,
            revision,
            revoked,
            _subscriptions: subscriptions,
            id: task.id.clone(),
            label: task.display_label().to_owned(),
            run_id: NEXT.fetch_add(1, Ordering::Relaxed),
        }))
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
        self.authorized(project, cx) && self.0.revision == configuration_revision(project, cx)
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
        active.push(ActiveRun {
            launch: self.clone(),
            control: Rc::new(control),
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
    cx: &App,
) -> Task<bool> {
    let tree = match source {
        TaskSourceKind::Worktree { id, .. } => Some(*id),
        TaskSourceKind::AbsPath { .. } => None,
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
        let origin = buffer.read(cx).file().map(|file| file.worktree_id(cx));
        self.schedule_resolved_task_internal(
            source,
            task,
            false,
            origin,
            Some(Box::new(on_complete)),
            window,
            cx,
        );
    }

    fn schedule_resolved_task_internal(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        origin: Option<WorktreeId>,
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
        let launch = TaskLaunch::new(self, &task_source_kind, &resolved_task, origin, cx);
        let template =
            current_template(self.project.read(cx), &task_source_kind, &resolved_task, cx);
        let save = resolved_task.resolved.save;
        let item = self.active_item(cx).map(|item| item.item_id());
        let task = cx.spawn_in(window, async move |workspace, cx| {
            let result = async {
                let exists = template.await;
                let can_run = |workspace: &mut Workspace, cx: &mut Context<Workspace>| {
                    let allowed = exists
                        && workspace.owns_window_chrome()
                        && workspace.can_schedule_tasks(cx)
                        && (save != SaveStrategy::Current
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
