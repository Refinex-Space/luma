mod application;
mod selection;

use crate::spring_dashboard::BootWorkspace;
use application::JavaTarget;
pub(crate) use application::toolbar;
use project::spring::dashboard::BootTarget;

use crate::{
    DebugPanel, NewProcessModal, NewProcessMode,
    debugger_panel::{DebugLaunch, DebugTarget},
};
use anyhow::{Context as _, Result, ensure};
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    Action, AppContext as _, DismissEvent, Entity, EntityId, Focusable as _, Task, WeakEntity,
    actions,
};
use language::{ParseStatus, language_settings::LanguageSettings};
use picker::{Picker, PickerDelegate};
use project::{
    ProjectPath, TaskContexts, TaskSourceKind, WorktreeId,
    task_inventory::Inventory,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use selection::SelectionMemory;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use task::{DebugScenario, ResolvedTask, TaskId, TaskTemplate};
use text::ToOffset as _;
use ui::{ButtonLike, ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

actions!(
    debugger,
    [
        /// Chooses a task or debug configuration without launching it.
        SelectRunConfiguration,
        /// Runs the selected task or opens the task picker.
        RunSelectedConfiguration,
        /// Starts the selected debugger configuration or opens the debugger picker.
        DebugSelectedConfiguration,
        /// Chooses a task to run.
        ChooseRunConfiguration,
        /// Chooses a configuration to debug.
        ChooseDebugConfiguration,
        /// Runs the task under the caret.
        RunContextConfiguration,
        /// Debugs the task under the caret.
        DebugContextConfiguration,
        /// Stops the active task or debugger, detaching from an attached process.
        StopActiveExecution,
        /// Follows the current editor when choosing what to run.
        ClearRunConfiguration,
    ]
);

#[derive(PartialEq, Eq, Clone)]
enum Identity {
    Service(Arc<BootTarget>),
    Task {
        template: Arc<TaskTemplate>,
        execution: Option<(TaskId, Option<PathBuf>)>,
    },
    Debug(Arc<DebugScenario>, Option<ProjectPath>),
}

#[derive(PartialEq, Eq, Clone)]
struct Pin {
    tree: WorktreeId,
    root: Arc<Path>,
    source: TaskSourceKind,
    identity: Identity,
    title: SharedString,
}

impl Pin {
    fn service(target: BootTarget) -> Self {
        Self {
            tree: target.key.tree,
            root: target.root().into(),
            title: target.key.name.clone().into(),
            source: TaskSourceKind::UserInput,
            identity: Identity::Service(Arc::new(target)),
        }
    }

    fn debug(&self) -> bool {
        matches!(self.identity, Identity::Debug(..) | Identity::Service(_))
    }

    fn project_service(&self, tree: WorktreeId, label: &str) -> bool {
        matches!(&self.source,TaskSourceKind::Worktree {id,directory_in_worktree,..} if *id==tree && directory_in_worktree.as_unix_str()==paths::local_settings_folder_name())
            && self.tree == tree
            && self
                .application()
                .is_some_and(|app| app.label.as_ref() == label)
    }

    fn detail(&self) -> SharedString {
        if let Identity::Service(target) = &self.identity {
            return format!("Spring Boot · {}", target.key.module).into();
        }
        let mode = if self.debug() {
            ui::t("Debug")
        } else {
            ui::t("Run")
        };
        let source = match &self.source {
            TaskSourceKind::AbsPath { .. } => ui::t("Global").to_owned(),
            TaskSourceKind::Worktree {
                directory_in_worktree,
                ..
            } => directory_in_worktree
                .parent()
                .filter(|parent| !parent.is_empty())
                .map(|directory| directory.as_unix_str().to_owned())
                .unwrap_or_else(|| ui::t("Project").to_owned()),
            TaskSourceKind::Language { name } => name.to_string(),
            TaskSourceKind::Lsp { language_name, .. } => format!("LSP · {language_name}"),
            TaskSourceKind::UserInput => ui::t("Terminal").to_owned(),
        };
        if let Some(application) = self.application() {
            let label = ui::t("Java Application");
            return match application.config["projectName"].as_str() {
                Some(module) => format!("{label} · {module} · {source}").into(),
                None => format!("{label} · {source}").into(),
            };
        }
        format!("{mode} · {source}").into()
    }
}

struct Candidate {
    pin: Pin,
    task: Option<ResolvedTask>,
}

struct Catalog {
    inventory: Entity<Inventory>,
    selection: tasks_ui::TaskSelection,
    revision: u64,
    access: WorktreeTrustVersion,
    active: Option<EntityId>,
    path: Option<ProjectPath>,
    tree: WorktreeId,
    root: Arc<Path>,
    contexts: TaskContexts,
    targets: Vec<Candidate>,
}

#[derive(Clone, Copy)]
enum Launch {
    Select,
    Selected(NewProcessMode),
    Choose(NewProcessMode),
    Context(NewProcessMode),
}

#[derive(Clone, Copy)]
enum StopTarget {
    Task(u64),
    Debug(DebugTarget),
}

impl StopTarget {
    fn stop(self, owner: &WeakEntity<Workspace>, debugger: &WeakEntity<DebugPanel>, cx: &mut App) {
        let Some(workspace) = owner.upgrade() else {
            return;
        };
        if !current_workspace(workspace.read(cx), owner, cx) {
            return;
        }
        match self {
            Self::Task(run_id) => workspace.update(cx, |workspace, cx| {
                if !workspace.stop_running_task(run_id, cx) {
                    RunToolbar::unavailable(workspace, cx);
                }
            }),
            Self::Debug(target) => {
                if workspace.read(cx).panel::<DebugPanel>(cx) == debugger.upgrade()
                    && let Some(state) = target.current(debugger, cx)
                {
                    state.update(cx, |state, cx| {
                        if state.session().read(cx).is_attached() {
                            state.detach_client(cx);
                        } else if state.session().read(cx).is_building()
                            || state.thread_id().is_none()
                        {
                            state
                                .session()
                                .update(cx, |session, cx| session.shutdown(cx).detach());
                        } else {
                            state.stop_thread(cx);
                        }
                    });
                }
            }
        }
    }
}

pub(super) fn edit_application_after_dismiss(
    owner: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        if let Some(workspace) = owner.upgrade() {
            workspace.update(cx, |workspace, cx| {
                if !workspace.has_active_modal(window, cx)
                    && !workspace.persistence_suspended()
                    && current_workspace(workspace, &owner, cx)
                {
                    crate::java::edit_application(workspace, None, window, cx)
                }
            });
        }
    });
}

pub(crate) fn current_workspace(
    workspace: &Workspace,
    owner: &WeakEntity<Workspace>,
    cx: &App,
) -> bool {
    workspace.multi_workspace().is_none_or(|multi| {
        multi
            .upgrade()
            .is_some_and(|multi| multi.read(cx).workspace().downgrade() == *owner)
    })
}

fn access(workspace: &Workspace, tree: WorktreeId, cx: &mut App) -> Option<WorktreeTrustVersion> {
    let project = workspace.project().read(cx);
    let store = project.worktree_store();
    let handle = project.worktree_for_id(tree, cx)?;
    let root = handle.read(cx);
    if !project.is_local()
        || project.is_shared()
        || project.is_read_only(cx)
        || !root.is_visible()
        || !root.is_local()
        || root.is_single_file()
    {
        return None;
    }
    TrustedWorktrees::try_get_global(cx)?.update(cx, |trust, cx| {
        trust.can_trust(&store, tree, cx).then_some(())?;
        trust.worktree_trust_version(&store, tree, cx)
    })
}

fn inventory(workspace: &Workspace, cx: &App) -> Option<Entity<Inventory>> {
    workspace
        .project()
        .read(cx)
        .task_store()
        .read(cx)
        .task_inventory()
        .cloned()
}

fn unique(targets: Vec<Candidate>, expected: &Pin) -> Option<Candidate> {
    let mut matches = targets
        .into_iter()
        .filter(|candidate| candidate.pin.same_entry(expected));
    let candidate = matches.next()?;
    (matches.next().is_none() && candidate.pin.matches(expected)).then_some(candidate)
}

impl Catalog {
    fn load(owner: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) -> Task<Result<Self>> {
        let initial = owner.update(cx, |workspace, cx| -> Result<_> {
            let path = workspace.active_project_path(cx);
            let mut visible = workspace
                .visible_worktrees(cx)
                .filter(|tree| !tree.read(cx).is_single_file());
            let tree = path
                .as_ref()
                .map(|path| path.worktree_id)
                .or_else(|| {
                    let tree = visible.next()?;
                    visible.next().is_none().then(|| tree.read(cx).id())
                })
                .context("Select a project file")?;
            drop(visible);
            ensure!(
                !workspace.persistence_suspended() && current_workspace(workspace, &owner, cx),
                "Workspace changed"
            );
            let grant = access(workspace, tree, cx).context("Restricted project")?;
            let root = workspace
                .project()
                .read(cx)
                .worktree_for_id(tree, cx)
                .context("Missing worktree")?
                .read(cx)
                .abs_path();
            let inventory = inventory(workspace, cx).context("No task inventory")?;
            let revision = inventory.read(cx).configuration_revision();
            let active = workspace.active_item(cx).map(|item| item.item_id());
            Ok((
                inventory,
                revision,
                grant,
                active,
                path,
                tree,
                root,
                tasks_ui::TaskSelection::capture(workspace, cx),
                tasks_ui::task_contexts(workspace, window, cx),
            ))
        });
        window.spawn(cx, async move |cx| {
            let (inventory, revision, grant, active, path, tree, root, selection, request) =
                initial??;
            let contexts = request.await;
            ensure!(contexts.worktree() == Some(tree), "Task context changed");
            let (templates, servers) = owner.update(cx, |workspace, cx| {
                ensure!(
                    access(workspace, tree, cx) == Some(grant)
                        && contexts.file(cx).is_none_or(|file| !file.is_private()),
                    "Restricted task source"
                );
                let buffer = contexts.location().map(|location| location.buffer.clone());
                let language = buffer
                    .as_ref()
                    .and_then(|buffer| buffer.read(cx).language().cloned());
                let templates = inventory
                    .read(cx)
                    .list_tasks(buffer, language, Some(tree), cx);
                let servers = editor::lsp_tasks(
                    workspace.project().clone(),
                    &contexts.lsp_task_sources,
                    contexts.latest_selection,
                    cx,
                );
                anyhow::Ok((templates, servers))
            })??;
            let tasks: Vec<_> = templates
                .await
                .into_iter()
                .filter_map(|(source, template)| {
                    // A default such as ${ZED_FILENAME:main.go} also resolves
                    // without a file. Prefer an actual editor substitution.
                    let resolved = contexts.resolve_task(&source, &template)?;
                    let task = if matches!(
                        source,
                        TaskSourceKind::Worktree { .. } | TaskSourceKind::AbsPath { .. }
                    ) && !tasks_ui::TaskSelection::task_uses_editor(&resolved)
                    {
                        contexts
                            .task_context_for_worktree_id(tree)
                            .and_then(|context| {
                                template.resolve_task(&source.to_id_base(), context)
                            })
                            .unwrap_or(resolved)
                    } else {
                        resolved
                    };
                    Some((source, task))
                })
                .collect();
            let servers: Vec<_> = servers
                .await
                .into_iter()
                .flat_map(|(source, tasks)| {
                    tasks
                        .into_iter()
                        .map(move |(_, task)| (source.clone(), task))
                })
                .collect();
            let scenarios = inventory.update(cx, |inventory, cx| {
                inventory.list_debug_scenarios(&contexts, servers.clone(), tasks.clone(), true, cx)
            });
            let (_, scenarios) = scenarios.await;
            // Locators also produce scenarios from tasks.json. Those belong to
            // the active language provider, not to the saved debug.json file.
            let task_sources: collections::HashSet<_> = tasks
                .iter()
                .chain(&servers)
                .map(|(source, _)| source.clone())
                .collect();
            let mut targets: Vec<_> = servers
                .into_iter()
                .chain(tasks)
                .map(|(source, task)| Candidate {
                    pin: Pin {
                        title: if matches!(
                            source,
                            TaskSourceKind::Worktree { .. } | TaskSourceKind::AbsPath { .. }
                        ) {
                            task.original_task().label.clone().into()
                        } else {
                            task.display_label().to_owned().into()
                        },
                        identity: Identity::Task {
                            template: Arc::new(task.original_task().clone()),
                            execution: Some((task.id.clone(), task.resolved.cwd.clone())),
                        },
                        tree,
                        root: root.clone(),
                        source,
                    },
                    task: Some(task),
                })
                .collect();
            targets.extend(scenarios.into_iter().map(|(source, scenario)| Candidate {
                pin: Pin {
                    title: scenario.label.clone(),
                    identity: Identity::Debug(
                        Arc::new(scenario),
                        path.clone().filter(|_| task_sources.contains(&source)),
                    ),
                    tree,
                    root: root.clone(),
                    source,
                },
                task: None,
            }));
            let services = owner.read_with(cx, |workspace, cx| {
                BootWorkspace::choices(workspace, tree, cx)
            })?;
            targets.extend(services.into_iter().map(|target| Candidate {
                pin: Pin::service(target),
                task: None,
            }));
            Ok(Self {
                inventory,
                selection,
                revision,
                access: grant,
                tree,
                root,
                path,
                active,
                contexts,
                targets,
            })
        })
    }

    fn current(&self, workspace: &Workspace, owner: &WeakEntity<Workspace>, cx: &mut App) -> bool {
        !workspace.persistence_suspended()
            && current_workspace(workspace, owner, cx)
            && self.active == workspace.active_item(cx).map(|item| item.item_id())
            && self.path == workspace.active_project_path(cx)
            && inventory(workspace, cx).as_ref() == Some(&self.inventory)
            && self.revision == self.inventory.read(cx).configuration_revision()
            && workspace
                .project()
                .read(cx)
                .worktree_for_id(self.tree, cx)
                .is_some_and(|tree| tree.read(cx).abs_path() == self.root)
            && self.contexts.file(cx).is_none_or(|file| !file.is_private())
            && access(workspace, self.tree, cx) == Some(self.access)
    }
}

struct Selector {
    toolbar: WeakEntity<RunToolbar>,
    selection: tasks_ui::TaskSelection,
    generation: u64,
    entries: Vec<Pin>,
    matches: Vec<StringMatch>,
    selected: usize,
}

impl PickerDelegate for Selector {
    type ListItem = ListItem;
    fn name() -> &'static str {
        "run configuration"
    }
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        ui::t("Select a run or debug configuration").into()
    }
    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let mut candidates = vec![StringMatchCandidate::new(0, ui::t("Current File"))];
        candidates.extend(self.entries.iter().enumerate().map(|(index, pin)| {
            StringMatchCandidate::new(index + 1, &format!("{} {}", pin.title, pin.detail()))
        }));
        cx.spawn(async move |picker, cx| {
            let matches = fuzzy::match_strings(
                &candidates,
                &query,
                true,
                true,
                500,
                &Default::default(),
                cx.background_executor().clone(),
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected = 0;
                    cx.notify();
                })
                .log_err();
        })
    }
    fn confirm(&mut self, _: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(hit) = self.matches.get(self.selected) else {
            return;
        };
        let pin = match hit.candidate_id.checked_sub(1) {
            Some(index) => {
                let Some(pin) = self.entries.get(index) else {
                    return;
                };
                Some(pin.clone())
            }
            None => None,
        };
        if let Some(toolbar) = self.toolbar.upgrade() {
            let owner = toolbar.read(cx).workspace.clone();
            owner
                .update(cx, |workspace, cx| {
                    if toolbar.read(cx).generation != self.generation
                        || !current_workspace(workspace, &owner, cx)
                        || workspace.persistence_suspended()
                    {
                        return;
                    }
                    if let Some(pin) = &pin
                        && (!self.selection.current(
                            workspace,
                            workspace.project().read(cx),
                            Some(pin.tree),
                            &pin.source,
                            matches!(pin.identity, Identity::Debug(_, Some(_))),
                            cx,
                        ) || !pin.available(workspace, cx)
                            || self
                                .entries
                                .iter()
                                .filter(|other| other.same_entry(pin))
                                .count()
                                != 1)
                    {
                        return RunToolbar::unavailable(workspace, cx);
                    }
                    toolbar.update(cx, |bar, cx| bar.select(workspace, pin, cx));
                })
                .log_err();
        }
        cx.emit(DismissEvent);
    }
    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }
    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let bar = self.toolbar.upgrade()?;
        let workspace = bar.read(cx).workspace.upgrade()?;
        let owner = workspace.read(cx);
        let project = owner.project().read(cx);
        if !owner
            .visible_worktrees(cx)
            .any(|tree| project.java_project(tree.read(cx).id()).is_some())
        {
            return None;
        }
        let action = crate::java::EditApplication;
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("edit-application", ui::t("Edit Configurations…"))
                        .start_icon(Icon::new(IconName::Settings).size(IconSize::Small))
                        .key_binding(ui::KeyBinding::for_action(&action, cx))
                        .tab_index(0_isize)
                        .on_click(cx.listener(move |_, _, window, cx| {
                            cx.emit(DismissEvent);
                            edit_application_after_dismiss(workspace.downgrade(), window, cx);
                        })),
                )
                .into_any_element(),
        )
    }
    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let hit = self.matches.get(index)?;
        let pin = hit
            .candidate_id
            .checked_sub(1)
            .and_then(|index| self.entries.get(index));
        let (title, icon) = match pin {
            Some(pin) => (
                pin.title.clone(),
                if matches!(pin.identity, Identity::Service(_)) {
                    IconName::Server
                } else if pin.application().is_some() {
                    IconName::PlayFilled
                } else if pin.debug() {
                    IconName::Debug
                } else {
                    IconName::PlayOutlined
                },
            ),
            None => (ui::t("Current File").into(), IconName::File),
        };
        Some(
            ListItem::new(("run-configuration", index))
                .inset(true)
                .toggle_state(selected)
                .spacing(ListItemSpacing::Sparse)
                .start_slot(Icon::new(icon).color(Color::Muted))
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .justify_between()
                        .child(Label::new(title).truncate())
                        .when_some(pin, |row, pin| {
                            row.child(
                                Label::new(pin.detail())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                ),
        )
    }
}

pub(crate) struct RunToolbar {
    workspace: WeakEntity<Workspace>,
    debugger: WeakEntity<DebugPanel>,
    selected: Option<Pin>,
    memory: SelectionMemory,
    generation: u64,
    preparing_java: bool,
    pending: Option<Task<()>>,
}

impl RunToolbar {
    pub(crate) fn install(
        workspace: &mut Workspace,
        panel: &Entity<DebugPanel>,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let owner = cx.weak_entity();
        let debugger = panel.downgrade();
        let workspace_handle = cx.entity();
        let toolbar = cx.new(|cx| {
            cx.observe(&workspace_handle, |bar: &mut Self, _, cx| {
                bar.restore_selection(cx);
                cx.notify();
            })
            .detach();
            Self::observe_selection(workspace, cx);
            cx.observe(panel, |_, _, cx| cx.notify()).detach();
            Self {
                workspace: owner,
                debugger,
                selected: None,
                memory: SelectionMemory::default(),
                generation: 0,
                preparing_java: false,
                pending: None,
            }
        });
        let handle = toolbar.downgrade();
        workspace.register_action_renderer(move |div, workspace, _, cx| {
            use NewProcessMode::{Debug, Task};
            let stop = handle.clone();
            let has_execution = workspace.running_task(cx).is_some()
                || BootWorkspace::execution(workspace, cx).is_some()
                || handle.upgrade().is_some_and(|bar| {
                    bar.read(cx).preparing_java || bar.read(cx).active_session(cx).is_some()
                });
            div.on_action(Self::handler::<SelectRunConfiguration>(
                &handle,
                Launch::Select,
            ))
            .on_action(Self::handler::<RunSelectedConfiguration>(
                &handle,
                Launch::Selected(Task),
            ))
            .on_action(Self::handler::<DebugSelectedConfiguration>(
                &handle,
                Launch::Selected(Debug),
            ))
            .on_action(Self::handler::<ChooseRunConfiguration>(
                &handle,
                Launch::Choose(Task),
            ))
            .on_action(Self::handler::<ChooseDebugConfiguration>(
                &handle,
                Launch::Choose(Debug),
            ))
            .on_action(Self::handler::<RunContextConfiguration>(
                &handle,
                Launch::Context(Task),
            ))
            .on_action(Self::handler::<DebugContextConfiguration>(
                &handle,
                Launch::Context(Debug),
            ))
            .when(has_execution, |div| {
                div.on_action(move |_: &StopActiveExecution, window, cx| {
                    stop.update(cx, |bar, cx| bar.stop_active(window, cx))
                        .log_err();
                })
            })
        });
        let handle = toolbar.downgrade();
        workspace.register_action(move |workspace, _: &ClearRunConfiguration, _, cx| {
            handle
                .update(cx, |bar, cx| {
                    if current_workspace(workspace, &bar.workspace, cx)
                        && !workspace.persistence_suspended()
                    {
                        bar.select(workspace, None, cx);
                    }
                })
                .log_err();
        });
        toolbar
    }

    fn handler<A: Action>(
        toolbar: &WeakEntity<Self>,
        command: Launch,
    ) -> impl Fn(&A, &mut Window, &mut App) + use<A> {
        let toolbar = toolbar.clone();
        move |_, window, cx| {
            toolbar
                .update(cx, |bar, cx| bar.launch(command, window, cx))
                .log_err();
        }
    }

    fn launch(&mut self, command: Launch, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        if !workspace.update(cx, |workspace, cx| {
            current_workspace(workspace, &self.workspace, cx)
                && !workspace.has_active_modal(window, cx)
        }) {
            return;
        }
        match command {
            Launch::Select => self.resolve(None, window, cx),
            Launch::Choose(mode) => self.open(mode, window, cx),
            Launch::Selected(mode) => {
                if let Some(Identity::Service(target)) =
                    self.selected.as_ref().map(|pin| &pin.identity)
                {
                    workspace.update(cx, |workspace, cx| {
                        if !BootWorkspace::launch_target(workspace, target, mode, window, cx) {
                            Self::unavailable(workspace, cx);
                        }
                    });
                } else if let Some(pin) = self
                    .selected
                    .as_ref()
                    .filter(|pin| pin.application().is_some())
                {
                    self.start_java(pin.tree, JavaTarget::Saved(pin.clone()), mode, window, cx);
                } else if let Some(pin) = self.selected.as_ref()
                    && pin.debug() == (mode == NewProcessMode::Debug)
                {
                    self.resolve(Some(pin.clone()), window, cx);
                } else if self.selected.is_some()
                    || !self.current_java(&workspace, mode, window, cx)
                {
                    self.open(mode, window, cx);
                }
            }
            Launch::Context(mode) => {
                if !self.current_java(&workspace, mode, window, cx) {
                    self.context(&workspace, mode, window, cx);
                }
            }
        }
    }

    pub(crate) fn select_service(
        &mut self,
        workspace: &Workspace,
        target: BootTarget,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some()
            || !current_workspace(workspace, &self.workspace, cx)
            || workspace.persistence_suspended()
        {
            return;
        }
        if let Some(label) = target.application_name() {
            let current = inventory(workspace, cx).and_then(|inventory| {
                inventory
                    .read(cx)
                    .worktree_scenarios_from_settings(target.key.tree)
                    .find(|(source, scenario)| {
                        matches!(source,TaskSourceKind::Worktree {directory_in_worktree,..}
                    if directory_in_worktree.as_unix_str()==paths::local_settings_folder_name())
                            && scenario.label.as_ref() == label
                    })
                    .map(|(_, scenario)| scenario)
            });
            if let Some(definition) = current {
                self.select_application(workspace, target.key.tree, &definition, cx);
            }
        } else {
            self.select(workspace, Some(Pin::service(target)), cx);
        }
    }

    fn select(&mut self, workspace: &Workspace, pin: Option<Pin>, cx: &mut Context<Self>) {
        self.memory.save(workspace, pin.as_ref(), cx);
        self.generation = self.generation.wrapping_add(1);
        self.preparing_java = false;
        self.pending = None;
        self.selected = pin;
        cx.notify();
    }

    fn context(
        &mut self,
        workspace: &Entity<Workspace>,
        mode: NewProcessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = self.workspace.clone();
        let Some(editor) = workspace.read(cx).active_item_as::<editor::Editor>(cx) else {
            return self.open(mode, window, cx);
        };
        if editor.read(cx).selections.count() != 1
            || !editor.focus_handle(cx).contains_focused(window, cx)
        {
            return self.open(mode, window, cx);
        }
        // SpawnNearestTask may pick a neighboring declaration or the first of several tasks.
        let Some((buffer, row, tasks)) =
            editor.update(cx, |editor, cx| editor.find_enclosing_node_task(cx))
        else {
            return self.open(mode, window, cx);
        };
        let [(source, template)] = tasks.templates.as_slice() else {
            return self.open(mode, window, cx);
        };
        let Some(path) = workspace.read(cx).active_project_path(cx) else {
            return self.open(mode, window, cx);
        };
        let tree = path.worktree_id;
        let Some(grant) = workspace.update(cx, |workspace, cx| access(workspace, tree, cx)) else {
            self.workspace.update(cx, Self::unavailable).log_err();
            return;
        };
        let document = buffer.read(cx);
        if *document.parse_status().borrow() != ParseStatus::Idle
            || document.file().is_none_or(|file| {
                file.is_private() || ProjectPath::from_file(file.as_ref(), cx) != path
            })
        {
            self.workspace.update(cx, Self::unavailable).log_err();
            return;
        }
        let selection = *editor.read(cx).selections.newest_anchor();
        let snapshot = document.snapshot();
        let head = editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .anchor_to_buffer_anchor(selection.head())
            .map(|(anchor, _)| anchor);
        let Some(head) = head.filter(|head| head.buffer_id == document.remote_id()) else {
            return self.open(mode, window, cx);
        };
        let caret = head.to_offset(&snapshot);
        let range = tasks.context_range.start.0..tasks.context_range.end.0;
        let position = text::Point::new(row, tasks.column);
        if !range.contains(&caret)
            || range.end > snapshot.len()
            || snapshot.clip_point(position, text::Bias::Right) != position
        {
            return self.open(mode, window, cx);
        }
        let project = workspace.read(cx).project().clone();
        let Some(catalog) = inventory(workspace.read(cx), cx) else {
            return self.open(mode, window, cx);
        };
        let revision = catalog.read(cx).configuration_revision();
        let source = source.clone();
        let template = template.clone();
        let origin = tasks_ui::TaskSelection::capture(workspace.read(cx), cx);
        if !workspace::tasks::task_source_is_current(project.read(cx), document, &source, cx) {
            self.workspace.update(cx, Self::unavailable).log_err();
            return;
        }
        let adapter = LanguageSettings::for_buffer(document, cx)
            .debuggers
            .first()
            .map(SharedString::from)
            .or_else(|| {
                document
                    .language()?
                    .config()
                    .debuggers
                    .first()
                    .map(SharedString::from)
            });
        let location = snapshot.anchor_at(position, text::Bias::Right);
        let request = if matches!(source, TaskSourceKind::Lsp { .. }) {
            let sources = editor.update(cx, |editor, cx| editor.lsp_task_sources(false, false, cx));
            let servers = editor::lsp_tasks(project.clone(), &sources, Some(head), cx);
            let buffer = buffer.clone();
            let snapshot = snapshot.clone();
            let source = source.clone();
            let template = template.clone();
            cx.background_spawn(async move {
                let mut found = servers
                    .await
                    .into_iter()
                    .flat_map(|(kind, tasks)| {
                        tasks
                            .into_iter()
                            .map(move |(link, task)| (kind.clone(), link, task))
                    })
                    .filter(|(_, link, _)| {
                        link.as_ref().is_some_and(|link| {
                            link.target.buffer == buffer
                                && snapshot.can_resolve(&link.target.range.start)
                                && snapshot.can_resolve(&link.target.range.end)
                                && link.target.range.start.to_offset(&snapshot) <= caret
                                && caret < link.target.range.end.to_offset(&snapshot)
                        })
                    });
                found.next().is_some_and(|(kind, _, task)| {
                    kind == source && task.original_task() == &template && found.next().is_none()
                })
            })
        } else {
            // The gutter survives a reparse. Confirm its binding against the live syntax and inventory.
            if !snapshot.runnable_ranges(caret..caret + 1).any(|runnable| {
                runnable.full_range == range
                    && runnable.extra_captures == tasks.extra_variables
                    && runnable
                        .runnable
                        .tags
                        .iter()
                        .any(|tag| template.tags.iter().any(|name| name.as_str() == &*tag.0))
            }) {
                return self.open(mode, window, cx);
            }
            let templates = catalog.read(cx).list_tasks(
                Some(buffer.clone()),
                document.language().cloned(),
                Some(tree),
                cx,
            );
            let source = source.clone();
            let template = template.clone();
            cx.background_spawn(async move {
                let mut found = templates.await.into_iter().filter(|(_, candidate)| {
                    candidate.tags.iter().any(|tag| template.tags.contains(tag))
                });
                found.next().is_some_and(|(kind, candidate)| {
                    kind == source && candidate == template && found.next().is_none()
                })
            })
        };
        let captures = tasks
            .extra_variables
            .iter()
            .map(|(key, value)| {
                (
                    task::VariableName::Custom(key.clone().into()),
                    value.clone(),
                )
            })
            .collect();
        let context = project
            .read(cx)
            .task_store()
            .clone()
            .update(cx, |store, cx| {
                store.task_context_for_location(
                    captures,
                    project::Location {
                        buffer: buffer.clone(),
                        range: location..location,
                    },
                    cx,
                )
            });
        let dap_store = project.read(cx).dap_store();
        self.pending = Some(cx.spawn_in(window, async move |toolbar, cx| {
            let context = context.await;
            let task = match (&context, request.await) {
                (Ok(Some(context)), true) => template.resolve_task(&source.to_id_base(), context),
                _ => None,
            };
            let scenario = if mode == NewProcessMode::Debug
                && let Some(task) = &task
                && let Some(adapter) = adapter
            {
                dap_store
                    .update(cx, |store, cx| {
                        store.debug_scenario_for_build_task(
                            task.original_task().clone(),
                            adapter.into(),
                            task.display_label().to_owned().into(),
                            cx,
                        )
                    })
                    .await
            } else {
                None
            };
            toolbar
                .update(cx, |toolbar, cx| {
                    toolbar.pending = None;
                    cx.notify();
                })
                .log_err();
            owner
                .update_in(cx, |workspace, window, cx| {
                    let current = current_workspace(workspace, &owner, cx)
                        && workspace.active_item_as::<editor::Editor>(cx).as_ref() == Some(&editor)
                        && workspace.active_project_path(cx).as_ref() == Some(&path)
                        && editor.focus_handle(cx).contains_focused(window, cx)
                        && editor.read(cx).selections.count() == 1
                        && *editor.read(cx).selections.newest_anchor() == selection
                        && buffer.read(cx).version() == *snapshot.version()
                        && origin.current(
                            workspace,
                            workspace.project().read(cx),
                            Some(tree),
                            &source,
                            true,
                            cx,
                        )
                        && buffer
                            .read(cx)
                            .file()
                            .is_some_and(|file| !file.is_private())
                        && inventory(workspace, cx).as_ref() == Some(&catalog)
                        && catalog.read(cx).configuration_revision() == revision
                        && access(workspace, tree, cx) == Some(grant)
                        && !workspace.has_active_modal(window, cx);
                    if !current || context.is_err() {
                        return Self::unavailable(workspace, cx);
                    }
                    match (mode, task, scenario, context) {
                        (NewProcessMode::Task, Some(task), _, _) => {
                            let Some(document) = origin.document() else {
                                return Self::unavailable(workspace, cx);
                            };
                            workspace
                                .schedule_selected_task(document, source, task, false, window, cx);
                        }
                        (NewProcessMode::Debug, _, Some(scenario), Ok(Some(context))) => {
                            let Some(panel) = workspace.panel::<DebugPanel>(cx) else {
                                return Self::unavailable(workspace, cx);
                            };
                            panel.update(cx, |panel, cx| {
                                panel.start_selected_session(
                                    scenario,
                                    project::DebugScenarioContext {
                                        task_context: context.into(),
                                        active_buffer: Some(buffer.downgrade()),
                                        worktree_id: Some(tree),
                                    },
                                    Some((origin, source)),
                                    window,
                                    cx,
                                );
                            });
                        }
                        _ => NewProcessModal::show(workspace, window, mode, None, cx),
                    }
                })
                .log_err();
        }));
        cx.notify();
    }

    fn resolve(&mut self, selected: Option<Pin>, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let owner = self.workspace.clone();
        let handle = cx.weak_entity();
        let generation = self.generation;
        let request = Catalog::load(owner.clone(), window, cx);
        self.pending = Some(cx.spawn_in(window, async move |toolbar, cx| {
            let catalog = request.await;
            let current = toolbar
                .update(cx, |toolbar, cx| {
                    if toolbar.generation != generation {
                        return false;
                    }
                    toolbar.pending = None;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            owner
                .update_in(cx, |workspace, window, cx| {
                    let Ok(catalog) = catalog else {
                        Self::unavailable(workspace, cx);
                        return;
                    };
                    if !catalog.current(workspace, &owner, cx)
                        || workspace.has_active_modal(window, cx)
                    {
                        Self::unavailable(workspace, cx);
                        return;
                    }
                    if let Some(pin) = selected {
                        let Some(target) = unique(catalog.targets, &pin) else {
                            Self::unavailable(workspace, cx);
                            return;
                        };
                        let pin = target.pin;
                        if !pin.available(workspace, cx) {
                            return Self::unavailable(workspace, cx);
                        }
                        let uses_editor = match &pin.identity {
                            Identity::Service(_) => return Self::unavailable(workspace, cx),
                            Identity::Debug(scenario, path) => {
                                path.is_some() || DebugLaunch::uses_editor(scenario)
                            }
                            Identity::Task { .. } => target
                                .task
                                .as_ref()
                                .is_some_and(tasks_ui::TaskSelection::task_uses_editor),
                        };
                        if uses_editor && catalog.contexts.location().is_none()
                            || !catalog.selection.current(
                                workspace,
                                workspace.project().read(cx),
                                Some(pin.tree),
                                &pin.source,
                                uses_editor,
                                cx,
                            )
                        {
                            return Self::unavailable(workspace, cx);
                        }
                        match (&pin.identity, target.task) {
                            (Identity::Task { .. }, Some(task)) => {
                                handle
                                    .update(cx, |bar, cx| {
                                        bar.selected = Some(pin.clone());
                                        cx.notify();
                                    })
                                    .log_err();
                                catalog
                                    .selection
                                    .schedule(workspace, pin.source, task, false, window, cx);
                            }
                            (Identity::Debug(scenario, _), None) => {
                                let Some(context) = catalog.contexts.active_context() else {
                                    Self::unavailable(workspace, cx);
                                    return;
                                };
                                let buffer = catalog
                                    .contexts
                                    .location()
                                    .filter(|_| uses_editor)
                                    .map(|location| location.buffer.clone());
                                let Some(panel) = workspace.panel::<DebugPanel>(cx) else {
                                    return Self::unavailable(workspace, cx);
                                };
                                panel.update(cx, |panel, cx| {
                                    panel.start_selected_session(
                                        scenario.as_ref().clone(),
                                        project::DebugScenarioContext {
                                            task_context: context.clone().into(),
                                            active_buffer: buffer.as_ref().map(Entity::downgrade),
                                            worktree_id: Some(pin.tree),
                                        },
                                        Some((catalog.selection, pin.source)),
                                        window,
                                        cx,
                                    );
                                });
                            }
                            _ => Self::unavailable(workspace, cx),
                        }
                    } else {
                        let entries = catalog
                            .targets
                            .into_iter()
                            .map(|target| target.pin)
                            .collect();
                        workspace.toggle_modal(window, cx, |window, cx| {
                            Picker::uniform_list(
                                Selector {
                                    toolbar: handle,
                                    selection: catalog.selection,
                                    generation,
                                    entries,
                                    matches: Vec::new(),
                                    selected: 0,
                                },
                                window,
                                cx,
                            )
                        });
                    }
                })
                .log_err();
        }));
        cx.notify();
    }

    fn unavailable(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
        workspace.show_toast(Toast::new(NotificationId::unique::<Self>(),
            ui::t("Run target unavailable. Select a trusted project file and choose the configuration again.")), cx);
    }

    fn open(&self, mode: NewProcessMode, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                if current_workspace(workspace, &self.workspace, cx) {
                    NewProcessModal::show(workspace, window, mode, None, cx);
                }
            })
            .log_err();
    }
}

impl RunToolbar {
    fn active_session(&self, cx: &App) -> Option<Entity<crate::DebugSession>> {
        self.debugger
            .upgrade()
            .and_then(|panel| panel.read(cx).active_session())
            .filter(|session| !session.read(cx).session(cx).read(cx).is_terminated())
    }

    fn stop_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        if !current_workspace(workspace.read(cx), &self.workspace, cx) {
            return;
        }
        if self.preparing_java {
            return self.cancel_java(self.generation, cx);
        }
        let running = workspace.read(cx).running_task(cx);
        let session = self.active_session(cx);
        let debug = session.as_ref().map(|session| {
            StopTarget::Debug(DebugTarget::new(session.read(cx).running_state(), cx))
        });
        match (running, debug) {
            (Some(run), Some(debug)) => {
                let session = session.map(|session| session.read(cx).session(cx));
                let action = if session
                    .as_ref()
                    .is_some_and(|session| session.read(cx).is_attached())
                {
                    ui::t("Detach")
                } else {
                    ui::t("Stop Debugging")
                };
                let label = session.and_then(|session| session.read(cx).label());
                let detail = format!(
                    "{} · {}\n{} · {}",
                    ui::t("Stop Task"),
                    run.label,
                    action,
                    label.as_deref().unwrap_or_else(|| ui::t("Debug"))
                );
                let answer = window.prompt(
                    gpui::PromptLevel::Warning,
                    ui::t("Choose an execution to stop"),
                    Some(&detail),
                    &[ui::t("Cancel"), ui::t("Stop Task"), action],
                    cx,
                );
                cx.spawn_in(window, async move |bar, cx| {
                    let target = match answer.await {
                        Ok(1) => StopTarget::Task(run.run_id),
                        Ok(2) => debug,
                        _ => return,
                    };
                    bar.update(cx, |bar, cx| target.stop(&bar.workspace, &bar.debugger, cx))
                        .log_err();
                })
                .detach();
            }
            (Some(run), None) => {
                StopTarget::Task(run.run_id).stop(&self.workspace, &self.debugger, cx)
            }
            (None, Some(debug)) => debug.stop(&self.workspace, &self.debugger, cx),
            (None, None) => {
                if let Some(execution) = BootWorkspace::execution(workspace.read(cx), cx) {
                    execution.perform(false, window, cx);
                }
            }
        }
    }

    fn restart(&self, id: u64, target: Pin, cx: &mut Context<Self>) {
        let handle = cx.weak_entity();
        self.workspace
            .update(cx, |workspace, cx| {
                if !current_workspace(workspace, &self.workspace, cx) {
                    return;
                }
                let stopped = workspace.stop_running_task_then(id, cx, move |_, window, cx| {
                    window.defer(cx, move |window, cx| {
                        handle
                            .update(cx, |bar, cx| {
                                if bar.selected.as_ref() == Some(&target) && bar.pending.is_none() {
                                    bar.launch(Launch::Selected(NewProcessMode::Task), window, cx);
                                }
                            })
                            .log_err();
                    });
                });
                if !stopped {
                    Self::unavailable(workspace, cx);
                }
            })
            .log_err();
    }
}

impl Render for RunToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(workspace) = self.workspace.upgrade() else {
            return div().into_any_element();
        };
        let owner = workspace.read(cx);
        if !owner.project().read(cx).is_local() || owner.project().read(cx).is_shared() {
            return div().into_any_element();
        }
        let running = owner.running_task(cx);
        let session = self.active_session(cx);
        let service = BootWorkspace::execution(owner, cx);
        let running_service = service.as_ref().is_some_and(|execution| {
            let Some(pin) = self.selected.as_ref() else {
                return false;
            };
            let target = &execution.target;
            if let Identity::Service(selected) = &pin.identity {
                return selected.as_ref() == target && pin.available(owner, cx);
            }
            let Some(label) = target.application_name() else {
                return false;
            };
            pin.project_service(target.key.tree, label)
                && pin.available(owner, cx)
                && BootWorkspace::available(owner, target, cx)
                && pin
                    .application()
                    .and_then(|application| {
                        BootWorkspace::application(owner, pin.tree, application, cx)
                    })
                    .as_ref()
                    == Some(target)
        });
        let ambiguous_stop = running.is_some() && session.is_some();
        let pinned_debug = self.selected.as_ref().is_some_and(Pin::debug);
        let java_application = self.selected.as_ref().is_some_and(|pin| {
            pin.application().is_some() || matches!(pin.identity, Identity::Service(_))
        });
        let java_editor =
            self.selected.is_none() && crate::java::editor_target(owner, cx).is_some();
        let selected_task = self.selected.as_ref().and_then(|pin| match &pin.identity {
            Identity::Task {
                execution: Some((task, _)),
                ..
            } => Some(task),
            _ => None,
        });
        let busy = self.pending.is_some().then(|| {
            if self.preparing_java {
                ui::t("Preparing Java application…")
            } else {
                ui::t("Loading run configurations")
            }
        });
        let label = self
            .selected
            .as_ref()
            .map(|pin| pin.title.clone())
            .unwrap_or_else(|| ui::t("Current File").into());
        let running_selected = running
            .as_ref()
            .is_some_and(|run| selected_task == Some(&run.id));

        let button = |id: ElementId,
                      label: SharedString,
                      icon,
                      color,
                      disabled: Option<&'static str>,
                      action: Option<&'static dyn Action>| {
            let shortcut = action.and_then(|action| {
                ui::KeyBinding::for_action(action, cx).keyboard_shortcut_text(window, cx)
            });
            IconButton::toolbar(id, icon, label.clone())
                .icon_color(color)
                .when_some(shortcut, |button, shortcut| {
                    button.aria_keyshortcuts(shortcut)
                })
                .when_some(disabled, |button, reason| {
                    button.disabled(true).aria_description(reason)
                })
                .tooltip(move |_, cx| {
                    if let Some(reason) = disabled {
                        Tooltip::with_meta(label.clone(), action, reason, cx)
                    } else if let Some(action) = action {
                        Tooltip::for_action(label.clone(), action, cx)
                    } else {
                        Tooltip::simple(label.clone(), cx)
                    }
                })
        };
        let mut actions = Vec::new();
        if self.preparing_java {
            let generation = self.generation;
            actions.push(
                button(
                    "stop-java-preparation".into(),
                    ui::t("Cancel Java launch").into(),
                    IconName::Stop,
                    Color::Error,
                    None,
                    Some(&StopActiveExecution),
                )
                .on_click(cx.listener(move |bar, _, _, cx| bar.cancel_java(generation, cx))),
            );
        } else if running_service && let Some(execution) = service.clone() {
            let disabled = if execution.state == project::spring::dashboard::BootState::Running {
                busy
            } else {
                Some(ui::t("The application state changed. Try again."))
            };
            actions.push(
                button(
                    ("restart-service", execution.generation).into(),
                    format!("{} · {}", ui::t("Restart"), execution.target.key.name).into(),
                    IconName::RotateCcw,
                    Color::Success,
                    disabled,
                    None,
                )
                .on_click(move |_, window, cx| execution.perform(true, window, cx)),
            );
        } else if !running_selected {
            let (title, command, action): (_, _, &'static dyn Action) =
                if pinned_debug && !java_application {
                    (
                        ui::t("Choose Run Configuration"),
                        Launch::Choose(NewProcessMode::Task),
                        &ChooseRunConfiguration,
                    )
                } else {
                    (
                        ui::t("Run"),
                        Launch::Selected(NewProcessMode::Task),
                        &RunSelectedConfiguration,
                    )
                };
            actions.push(
                button(
                    "launch-configuration".into(),
                    title.into(),
                    IconName::PlayFilled,
                    Color::Success,
                    busy,
                    Some(action),
                )
                .on_click(cx.listener(move |bar, _, window, cx| bar.launch(command, window, cx))),
            );
        }
        if session.is_none() {
            let (title, command, action): (_, _, &'static dyn Action) =
                if pinned_debug || java_editor {
                    (
                        ui::t("Debug"),
                        Launch::Selected(NewProcessMode::Debug),
                        &DebugSelectedConfiguration,
                    )
                } else {
                    (
                        ui::t("Choose Debug Configuration"),
                        Launch::Choose(NewProcessMode::Debug),
                        &ChooseDebugConfiguration,
                    )
                };
            actions.push(
                button(
                    "debug-configuration".into(),
                    title.into(),
                    IconName::Debug,
                    Color::Success,
                    busy,
                    Some(action),
                )
                .on_click(cx.listener(move |bar, _, window, cx| bar.launch(command, window, cx))),
            );
        }
        if let Some(session) = session {
            let state = session.read(cx).running_state().clone();
            let target = DebugTarget::new(&state, cx);
            let attached = state.read(cx).session().read(cx).is_attached();
            let name = state.read(cx).session().read(cx).label();
            let title = |action: &'static str| -> SharedString {
                name.as_ref()
                    .map_or_else(|| action.into(), |name| format!("{action} · {name}").into())
            };
            if !attached {
                let debugger = self.debugger.clone();
                actions.push(
                    button(
                        target.button_id("restart-debug-session"),
                        title(ui::t("Restart")),
                        IconName::RotateCcw,
                        Color::Success,
                        None,
                        None,
                    )
                    .on_click(move |_, _, cx| {
                        if let Some(state) = target.current(&debugger, cx) {
                            state.update(cx, |state, cx| state.restart_session(cx));
                        }
                    }),
                );
            }
            actions.push(
                button(
                    target.button_id("stop-debug-session"),
                    title(if attached {
                        ui::t("Detach")
                    } else {
                        ui::t("Stop Debugging")
                    }),
                    if attached {
                        IconName::DebugDetach
                    } else {
                        IconName::Stop
                    },
                    Color::Error,
                    None,
                    (!ambiguous_stop).then_some(&StopActiveExecution as &dyn Action),
                )
                .on_click(cx.listener(move |bar, _, _, cx| {
                    StopTarget::Debug(target).stop(&bar.workspace, &bar.debugger, cx);
                })),
            );
        }
        if let Some(execution) = service {
            let disabled = (execution.state == project::spring::dashboard::BootState::Stopping)
                .then(|| ui::t("Stopping"));
            let shortcut = (running.is_none() && self.active_session(cx).is_none())
                .then_some(&StopActiveExecution as &dyn Action);
            actions.push(
                button(
                    ("stop-service", execution.generation).into(),
                    format!("{} · {}", ui::t("Stop"), execution.target.key.name).into(),
                    IconName::Stop,
                    Color::Error,
                    disabled,
                    shortcut,
                )
                .on_click(move |_, window, cx| execution.perform(false, window, cx)),
            );
        }
        if let Some(run) = running {
            let id = run.run_id;
            let disabled = if run.stopping {
                Some(ui::t("Stopping"))
            } else if !run.can_stop {
                Some(ui::t("This task cannot be stopped"))
            } else {
                None
            };
            if let Some(pin) = self.selected.clone().filter(|_| running_selected) {
                actions.push(
                    button(
                        ("restart-task", id).into(),
                        format!("{} · {}", ui::t("Restart"), run.label).into(),
                        IconName::RotateCcw,
                        Color::Success,
                        disabled.or(busy),
                        None,
                    )
                    .on_click(cx.listener(move |bar, _, _, cx| bar.restart(id, pin.clone(), cx))),
                );
            }
            actions.push(
                button(
                    ("stop-task", id).into(),
                    format!("{} · {}", ui::t("Stop Task"), run.label).into(),
                    IconName::Stop,
                    Color::Error,
                    disabled,
                    (!ambiguous_stop).then_some(&StopActiveExecution as &dyn Action),
                )
                .on_click(cx.listener(move |bar, _, _, cx| {
                    StopTarget::Task(id).stop(&bar.workspace, &bar.debugger, cx);
                })),
            );
        }

        // The title bar's right cluster has intrinsic width. Let only the configuration
        // label shrink, even when a task and a debug session run at the same time.
        let extent = ui::DynamicSpacing::Base24.rems(cx);
        let minimum = rems(3.) * window.rem_size();
        let controls = (extent + rems(0.125)) * window.rem_size() * actions.len() as f32;
        let width = (window.viewport_size().width * 0.25 - controls)
            .clamp(minimum, rems(13.) * window.rem_size());
        let select = ui::t("Select Run Configuration");
        let pinned = self.selected.is_some();
        let choose = cx.listener(|bar, _, window, cx| bar.launch(Launch::Select, window, cx));
        let trigger = gpui::container_query(move |size, window, cx| {
            ButtonLike::new("choose-run-configuration")
                .full_width()
                .height(extent.into())
                .tab_index(0isize)
                .aria_label(select)
                .aria_value(label.clone())
                .when_some(
                    ui::KeyBinding::for_action(&SelectRunConfiguration, cx)
                        .keyboard_shortcut_text(window, cx),
                    |button, shortcut| button.aria_keyshortcuts(shortcut),
                )
                .when_some(busy, |button, reason| {
                    button.disabled(true).aria_description(reason)
                })
                .child(
                    Icon::new(if pinned {
                        IconName::Pin
                    } else {
                        IconName::FileTextOutlined
                    })
                    .size(IconSize::Medium)
                    .color(Color::Muted),
                )
                .when(size.width > rems(5.) * window.rem_size(), |button| {
                    button.child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .child(Label::new(label.clone()).size(LabelSize::Small).truncate()),
                    )
                })
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(move |_, cx| {
                    Tooltip::with_meta(
                        select,
                        Some(&SelectRunConfiguration),
                        busy.map_or_else(|| label.clone(), SharedString::from),
                        cx,
                    )
                })
                .on_click(choose)
        })
        .w(width)
        .h(extent)
        .min_w(minimum);
        h_flex()
            .id("run-toolbar")
            .role(gpui::Role::Toolbar)
            .aria_label(ui::t("Run and Debug"))
            .debug_selector(|| "run-toolbar".into())
            .min_w_0()
            .gap_0p5()
            .on_key_down(cx.listener(|bar, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    bar.workspace
                        .update(cx, |workspace, cx| {
                            workspace.focus_center_pane(window, cx);
                        })
                        .log_err();
                    cx.stop_propagation();
                }
            }))
            .child(trigger)
            .children(actions)
            .into_any_element()
    }
}

#[cfg(feature = "test-support")]
pub fn run_configuration_ready(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<Picker<Selector>>(cx)
        .is_some_and(|picker| picker.read(cx).delegate.matches.len() > 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::trusted_worktrees::{self, PathTrust};
    use serde_json::json;
    use std::{cell::Cell, process::ExitStatus, rc::Rc};
    use task::{TaskContext, TaskTemplate};
    use util::{path, rel_path::rel_path};
    use workspace::{
        TerminalProvider,
        tasks::{RunningTaskControl, TaskLaunch},
    };

    async fn editor_fixture(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<RunToolbar>, VisualTestContext) {
        crate::tests::init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "main.go": "package main\nfunc main() {}\nfunc helper() {}",
                ".zed": {
                    "tasks.json": r#"[{"label":"Shop","command":"check"}]"#,
                    "debug.json": r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch"}]"#
                }
            }),
        )
        .await;
        let project =
            project::Project::test_with_worktree_trust(fs, [path!("/project").as_ref()], cx).await;
        let (tree, store, trust) = project.read_with(cx, |project, cx| {
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("project")
                .read(cx)
                .id();
            (
                tree,
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        let window = crate::tests::init_test_workspace(&project, cx).await;
        let mut visual = VisualTestContext::from_window(*window, cx);
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let toolbar = workspace.read_with(cx, |workspace, _| {
            workspace
                .debugger_provider()
                .and_then(|provider| provider.run_toolbar())
                .and_then(|view| view.downcast::<RunToolbar>().ok())
                .expect("run toolbar")
        });
        workspace
            .update_in(&mut visual, |workspace, window, cx| {
                workspace.open_path((tree, rel_path("main.go")), None, true, window, cx)
            })
            .await
            .expect("project editor");
        visual.run_until_parked();
        (workspace, toolbar, visual)
    }

    fn select_shop(workspace: &Entity<Workspace>, debug: bool, cx: &mut VisualTestContext) {
        cx.dispatch_action(SelectRunConfiguration);
        cx.run_until_parked();
        let picker = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<Picker<Selector>>(cx)
            })
            .expect("configuration picker");
        picker.update_in(cx, |picker, window, cx| {
            let index = picker
                .delegate
                .matches
                .iter()
                .position(|hit| {
                    hit.candidate_id
                        .checked_sub(1)
                        .and_then(|index| picker.delegate.entries.get(index))
                        .is_some_and(|entry| {
                            entry.title.as_ref() == "Shop" && entry.debug() == debug
                        })
                })
                .expect("matching task or debugger");
            picker.set_selected_index(index, None, true, window, cx);
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<Picker<Selector>>(cx).is_none());
        });
    }

    #[test]
    fn spring_boundary_only_root_application_can_control_a_project_service() {
        let tree = WorktreeId::from_usize(7);
        let mut pin = Pin {
            tree,
            root: PathBuf::from(path!("/root")).into(),
            title: "Demo".into(),
            source: TaskSourceKind::AbsPath {
                abs_path: path!("/global/debug.json").into(),
                id_base: "global debug.json".into(),
            },
            identity: Identity::Debug(
                Arc::new(project::debugger::java::scenario(
                    "Demo".into(),
                    json!({"request":"launch","projectName":"orders","mainClass":"p.Main","moduleDirectory":"app"}),
                )),
                None,
            ),
        };
        assert!(!pin.project_service(tree, "Demo"));
        pin.source = configuration_source(tree, "nested/.zed");
        assert!(!pin.project_service(tree, "Demo"));
        pin.source = configuration_source(tree, ".zed");
        assert!(pin.project_service(tree, "Demo"));
        assert!(!pin.project_service(WorktreeId::from_usize(8), "Demo"));
    }

    #[gpui::test]
    async fn java_application_global_pin_requires_unique_current_definition(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (inventory, tree, root) = workspace.read_with(cx, |workspace, cx| {
            let tree = workspace.active_project_path(cx).expect("file").worktree_id;
            let root = workspace
                .project()
                .read(cx)
                .worktree_for_id(tree, cx)
                .expect("tree")
                .read(cx)
                .abs_path();
            (inventory(workspace, cx).expect("inventory"), tree, root)
        });
        let original = project::debugger::java::scenario(
            "Demo".into(),
            json!({"request":"launch","mainClass":"p.Main"}),
        );
        let mut other = original.clone();
        other.config["args"] = json!(["updated"]);
        let file = Path::new(path!("/settings/debug.json"));
        let pin = Pin {
            tree,
            root,
            title: original.label.clone(),
            source: TaskSourceKind::AbsPath {
                abs_path: file.to_owned(),
                id_base: "global debug.json".into(),
            },
            identity: Identity::Debug(Arc::new(original.clone()), None),
        };
        for (definitions, expected) in [
            (vec![original.clone()], true),
            (vec![other.clone()], false),
            (vec![original, other], false),
            (Vec::new(), false),
        ] {
            let text = serde_json::to_string(&definitions).expect("definitions");
            inventory.update(cx, |inventory, _| {
                inventory
                    .update_file_based_scenarios(
                        project::task_store::TaskSettingsLocation::Global(file),
                        Some(&text),
                    )
                    .expect("scenarios")
            });
            let available = workspace.read_with(cx, |workspace, cx| pin.available(workspace, cx));
            assert_eq!(available, expected, "current global Java application");
        }
    }

    #[gpui::test]
    async fn run_toolbar_static_debug_survives_switching_files(cx: &mut TestAppContext) {
        switch_pinned_debug_file(false, cx).await;
    }

    #[gpui::test]
    async fn run_toolbar_dynamic_debug_resolves_the_new_editor(cx: &mut TestAppContext) {
        switch_pinned_debug_file(true, cx).await;
    }

    async fn switch_pinned_debug_file(dynamic: bool, cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        let (tree, fs) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                workspace.project().read(cx).fs().as_fake(),
            )
        });
        fs.insert_tree(
            path!("/project"),
            json!({"another.go": "package main\nfunc test() {}"}),
        )
        .await;
        cx.run_until_parked();
        if dynamic {
            workspace.update(cx, |workspace, cx| install_dynamic_targets(workspace, cx));
        }
        select_shop(&workspace, true, cx);
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((tree, rel_path("another.go")), None, true, window, cx)
            })
            .await
            .expect("second file");
        cx.run_until_parked();
        cx.update(|window, cx| change_document(&workspace, false, window, cx));
        dispatch("debugger::DebugSelectedConfiguration", cx);
        let session = workspace.read_with(cx, |workspace, cx| {
            workspace
                .panel::<DebugPanel>(cx)
                .expect("panel")
                .read(cx)
                .active_session()
                .expect("pin should survive an editor switch in its own worktree")
                .read(cx)
                .session(cx)
        });
        session.read_with(cx, |session, cx| {
            assert_eq!(
                session.worktree().map(|tree| tree.read(cx).id()),
                Some(tree)
            );
            if dynamic {
                let variables = &session.task_context().task_variables;
                assert_eq!(variables.get(&task::VariableName::Row), Some("2"));
                assert_eq!(
                    variables.get(&task::VariableName::Filename),
                    Some("another.go")
                );
            }
        });
        session.update(cx, |session, cx| session.shutdown(cx)).await;
    }

    #[gpui::test]
    async fn run_toolbar_reopens_only_the_original_trusted_worktree(cx: &mut TestAppContext) {
        let (previous, _, mut visual) = editor_fixture(cx).await;
        let (database_id, app_state, fs) = previous.update(&mut visual, |workspace, cx| {
            workspace.set_random_database_id();
            (
                workspace.database_id().expect("database ID"),
                workspace.app_state().clone(),
                workspace.project().read(cx).fs().as_fake(),
            )
        });
        select_shop(&previous, true, &mut visual);
        let database = cx.update(|cx| db::kvp::KeyValueStore::global(cx));
        let key = i64::from(database_id).to_string();
        let saved = || {
            database
                .scoped(selection::NAMESPACE)
                .read(&key)
                .expect("read selection")
        };
        let value = saved().expect("saved selection");
        assert_eq!(value.len(), 64);
        assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit()));

        fs.insert_tree(
            path!("/other"),
            json!({"main.go": "package main", ".zed": {
                "debug.json": r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch"}]"#
            }}),
        )
        .await;
        let project = project::Project::test_with_worktree_trust(
            fs,
            [path!("/other").as_ref(), path!("/project").as_ref()],
            cx,
        )
        .await;
        let (store, trust, original, other) = project.read_with(cx, |project, cx| {
            let tree_at = |path: &Path| {
                project
                    .visible_worktrees(cx)
                    .find(|tree| tree.read(cx).abs_path().as_ref() == path)
                    .expect("worktree")
                    .read(cx)
                    .id()
            };
            (
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
                tree_at(Path::new(path!("/project"))),
                tree_at(Path::new(path!("/other"))),
            )
        });
        let grant = |tree, cx: &mut TestAppContext| {
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            });
            cx.run_until_parked();
        };
        grant(other, cx);
        let window = cx.add_window(|window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(Some(database_id), project, app_state, window, cx));
            workspace::MultiWorkspace::new(workspace, window, cx)
        });
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("reopened workspace");
        let mut reopened = VisualTestContext::from_window(*window, cx);
        let panel = workspace
            .update_in(&mut reopened, |_, window, cx| {
                cx.spawn_in(window, async move |workspace, cx| {
                    DebugPanel::load(workspace, cx).await
                })
            })
            .await
            .expect("debug panel");
        let toolbar = workspace.update_in(&mut reopened, |workspace, window, cx| {
            workspace.add_panel(panel, window, cx);
            workspace
                .debugger_provider()
                .and_then(|provider| provider.run_toolbar())
                .and_then(|view| view.downcast::<RunToolbar>().ok())
                .expect("toolbar")
        });
        reopened.run_until_parked();
        assert!(toolbar.read_with(cx, |bar, _| bar.selected.is_none()));
        grant(original, cx);
        toolbar.read_with(cx, |bar, _| {
            let pin = bar
                .selected
                .as_ref()
                .expect("restored after trust and inventory loading");
            assert_eq!(pin.tree, original);
            assert!(pin.debug());
        });
        let cx = &mut reopened;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        for tree in [other, original] {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path((tree, rel_path("main.go")), None, true, window, cx)
                })
                .await
                .expect("editor");
            cx.run_until_parked();
            dispatch("debugger::DebugSelectedConfiguration", cx);
            let session = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .panel::<DebugPanel>(cx)
                    .expect("panel")
                    .read(cx)
                    .active_session()
                    .map(|session| session.read(cx).session(cx))
            });
            assert_eq!(session.is_some(), tree == original);
            if let Some(session) = session {
                assert_eq!(
                    session.read_with(cx, |session, cx| session
                        .worktree()
                        .map(|tree| tree.read(cx).id())),
                    Some(original)
                );
                session.update(cx, |session, cx| session.shutdown(cx)).await;
                cx.run_until_parked();
            }
        }
        dispatch("debugger::ClearRunConfiguration", cx);
        assert!(toolbar.read_with(cx, |bar, _| bar.selected.is_none()));
        assert_eq!(saved(), None);
    }

    #[gpui::test]
    async fn run_toolbar_dynamic_task_uses_the_new_row(cx: &mut TestAppContext) {
        let (workspace, toolbar, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.database_id().is_none());
            workspace.set_terminal_provider(Provider::default());
            install_dynamic_targets(workspace, cx);
        });
        select_shop(&workspace, false, cx);
        cx.update(|window, cx| change_document(&workspace, false, window, cx));
        dispatch("debugger::RunSelectedConfiguration", cx);
        workspace.read_with(cx, |workspace, cx| {
            let (_, task) = inventory(workspace, cx)
                .expect("inventory")
                .read(cx)
                .last_scheduled_task(None)
                .expect("scheduled task");
            assert_eq!(task.resolved.args, ["2"]);
            assert!(matches!(
                toolbar.read(cx).selected.as_ref().map(|pin| &pin.identity),
                Some(Identity::Task { execution: Some((id, _)), .. }) if id == &task.id
            ));
        });
        dispatch("debugger::StopActiveExecution", cx);
    }

    #[gpui::test]
    async fn run_toolbar_dynamic_task_prefers_current_values_over_declared_defaults(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        workspace.update(cx, |workspace, cx| {
            workspace.set_terminal_provider(Provider::default());
            let tree = workspace.active_project_path(cx).expect("source").worktree_id;
            let location = project::task_store::TaskSettingsLocation::Worktree(settings::SettingsLocation {
                worktree_id: tree,
                path: rel_path(".zed"),
            });
            let template = r#"[{"label":"Shop","command":"check","args":["${ZED_ROW:42}","${ZED_FILENAME:fallback.txt}"]}]"#;
            inventory(workspace,cx).expect("task inventory").update(cx,|inventory,_| {
                inventory.update_file_based_tasks(location, Some(template)).expect("task");
            });
        });
        select_shop(&workspace, false, cx);
        cx.update(|window, cx| change_document(&workspace, false, window, cx));
        dispatch("debugger::RunSelectedConfiguration", cx);
        workspace.read_with(cx, |workspace, cx| {
            let (_, task) = inventory(workspace, cx)
                .expect("inventory")
                .read(cx)
                .last_scheduled_task(None)
                .expect("selected task");
            assert_eq!(task.resolved.args, ["2", "main.go"]);
        });
        dispatch("debugger::StopActiveExecution", cx);
    }

    #[gpui::test]
    async fn run_toolbar_rejects_removed_replaced_and_ambiguous_definitions(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        select_shop(&workspace, true, cx);
        let (inventory, tree) = workspace.read_with(cx, |workspace, cx| {
            (
                inventory(workspace, cx).expect("inventory"),
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
            )
        });
        for contents in [
            Some(
                r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch","program":"other"}]"#,
            ),
            Some(
                r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch"},{"adapter":"fake-adapter","label":"Shop","request":"launch","program":"other"}]"#,
            ),
            None,
        ] {
            inventory.update(cx, |inventory, _| {
                let location = project::task_store::TaskSettingsLocation::Worktree(
                    settings::SettingsLocation {
                        worktree_id: tree,
                        path: rel_path(".zed"),
                    },
                );
                inventory
                    .update_file_based_scenarios(location, contents)
                    .expect("settings change");
            });
            dispatch("debugger::DebugSelectedConfiguration", cx);
            workspace.read_with(cx, |workspace, cx| {
                assert!(inventory.read(cx).last_scheduled_scenario().is_none());
                assert_eq!(
                    workspace
                        .project()
                        .read(cx)
                        .dap_store()
                        .read(cx)
                        .sessions()
                        .count(),
                    0
                );
            });
        }
    }

    #[gpui::test]
    async fn run_toolbar_stale_picker_cannot_restore_a_cleared_configuration(
        cx: &mut TestAppContext,
    ) {
        let (workspace, toolbar, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let key = workspace.update(cx, |workspace, _| {
            workspace.set_random_database_id();
            i64::from(workspace.database_id().expect("database ID")).to_string()
        });
        select_shop(&workspace, true, cx);
        cx.dispatch_action(SelectRunConfiguration);
        cx.run_until_parked();
        let picker = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<Picker<Selector>>(cx)
                .expect("selector")
        });
        picker.update_in(cx, |picker, window, cx| {
            let index = picker
                .delegate
                .matches
                .iter()
                .position(|hit| hit.candidate_id > 0)
                .expect("candidate");
            picker.set_selected_index(index, None, true, window, cx);
        });
        workspace.update(cx, |workspace, cx| {
            toolbar.update(cx, |bar, cx| {
                let pin = bar.selected.clone().expect("pin");
                bar.select(workspace, Some(pin), cx);
                bar.select(workspace, None, cx);
            });
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        toolbar.read_with(cx, |bar, cx| {
            assert!(bar.selected.is_none());
            assert!(
                db::kvp::KeyValueStore::global(cx)
                    .scoped(selection::NAMESPACE)
                    .read(&key)
                    .expect("read")
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn run_toolbar_run_does_not_launch_a_debug_pin(cx: &mut TestAppContext) {
        let (workspace, toolbar, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        select_shop(&workspace, true, cx);
        assert!(toolbar.read_with(cx, |bar, _| bar.selected.as_ref().is_some_and(Pin::debug)));
        cx.dispatch_action(RunSelectedConfiguration);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let modal = workspace
                .active_modal::<NewProcessModal>(cx)
                .expect("choose a normal task");
            assert!(matches!(modal.read(cx).mode(), NewProcessMode::Task));
            assert!(workspace.running_task(cx).is_none());
            assert!(
                workspace
                    .panel::<DebugPanel>(cx)
                    .expect("debug panel")
                    .read(cx)
                    .active_session()
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn run_toolbar_focus_breakpoints_from_editor_without_session(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        cx.update(|window, cx| {
            let editor = workspace
                .read(cx)
                .active_item_as::<editor::Editor>(cx)
                .expect("active editor");
            assert!(editor.focus_handle(cx).contains_focused(window, cx));
        });
        cx.dispatch_action(crate::FocusBreakpointList);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let workspace = workspace.read(cx);
            let panel = workspace.panel::<DebugPanel>(cx).expect("debug panel");
            assert!(workspace.is_panel_visible(panel.entity_id(), cx));
            assert!(panel.focus_handle(cx).contains_focused(window, cx));
        });
    }

    fn dispatch(name: &'static str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let action = cx.build_action(name, None).expect("registered action");
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Change {
        None,
        ForeignUpdate,
        Replaced,
        Deleted,
        RemovedRoot,
        Restricted,
        Retrusted,
        Cursor,
        DynamicCursor,
        DynamicEdit,
    }

    fn install_dynamic_targets(workspace: &Workspace, cx: &mut App) {
        let tree = workspace
            .active_project_path(cx)
            .expect("source")
            .worktree_id;
        let location = || {
            project::task_store::TaskSettingsLocation::Worktree(settings::SettingsLocation {
                worktree_id: tree,
                path: rel_path(".zed"),
            })
        };
        inventory(workspace, cx).expect("task inventory").update(cx, |inventory, _| {
            inventory.update_file_based_tasks(location(),
                Some(r#"[{"label":"Shop","command":"check","args":["$ZED_ROW"]}]"#))
                .expect("dynamic task");
            inventory.update_file_based_scenarios(location(),
                Some(r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch","args":["$ZED_ROW"]}]"#))
                .expect("dynamic debug target");
        });
    }

    fn change_document(
        workspace: &Entity<Workspace>,
        edit: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let editor = workspace
            .read(cx)
            .active_item_as::<editor::Editor>(cx)
            .expect("source editor");
        editor.update(cx, |editor, cx| {
            if edit {
                editor
                    .active_buffer(cx)
                    .expect("document")
                    .update(cx, |buffer, cx| {
                        buffer.edit([(0..0, "changed")], None, cx);
                    });
            } else {
                let before = *editor.selections.newest_anchor();
                editor.move_down(&zed_actions::editor::MoveDown, window, cx);
                assert_ne!(before, *editor.selections.newest_anchor());
            }
        });
    }

    async fn check_chooser(change: Change, debug: bool, cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        let (project, tree, inventory, trust) = workspace.update(cx, |workspace, cx| {
            workspace.set_terminal_provider(Provider::default());
            if matches!(change, Change::DynamicCursor | Change::DynamicEdit) {
                install_dynamic_targets(workspace, cx);
            }
            (
                workspace.project().clone(),
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                inventory(workspace, cx).expect("task inventory"),
                TrustedWorktrees::try_get_global(cx).expect("trust store"),
            )
        });
        let store = project.read_with(cx, |project, _| project.worktree_store());
        if change == Change::RemovedRoot {
            let fs = project.read_with(cx, |project, _| project.fs().as_fake());
            fs.insert_tree(path!("/other"), json!({"main.go": ""}))
                .await;
            let other = project
                .update(cx, |project, cx| {
                    project.create_worktree(path!("/other"), true, cx)
                })
                .await
                .expect("remaining root");
            let other = other.read_with(cx, |tree, _| tree.id());
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(other)].into_iter().collect(),
                    cx,
                );
            });
            cx.run_until_parked();
        }
        if debug {
            cx.dispatch_action(ChooseDebugConfiguration);
        } else {
            cx.dispatch_action(ChooseRunConfiguration);
        }
        cx.run_until_parked();
        let modal = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<NewProcessModal>(cx)
            })
            .expect("chooser");
        if debug {
            modal.update(cx, |modal, cx| {
                assert_eq!(modal.debug_picker_candidate_subtitles(cx).len(), 1);
            });
        }
        match change {
            Change::None => {}
            Change::ForeignUpdate => {
                let location = || {
                    project::task_store::TaskSettingsLocation::Worktree(
                        settings::SettingsLocation {
                            worktree_id: tree,
                            path: rel_path("module/.vscode"),
                        },
                    )
                };
                inventory.update(cx, |inventory, _| {
                    inventory.update_file_based_tasks(location(), Some(r#"[{"label":"Shop","command":"foreign"}]"#)).expect("ignore foreign task");
                    inventory.update_file_based_scenarios(location(), Some(r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch","program":"foreign"}]"#)).expect("ignore foreign scenario");
                });
            }
            Change::Replaced | Change::Deleted => {
                let location = project::task_store::TaskSettingsLocation::Worktree(
                    settings::SettingsLocation {
                        worktree_id: tree,
                        path: rel_path(".zed"),
                    },
                );
                inventory.update(cx, |inventory, _| {
                    if debug {
                        inventory.update_file_based_scenarios(location, (change == Change::Replaced)
                            .then_some(r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch","program":"replacement"}]"#))
                    } else {
                        inventory.update_file_based_tasks(location, (change == Change::Replaced)
                            .then_some(r#"[{"label":"Shop","command":"replacement"}]"#))
                    }
                }).expect("update task settings");
            }
            Change::RemovedRoot => {
                project.update(cx, |project, cx| project.remove_worktree(tree, cx));
                assert!(project.read_with(cx, |project, cx| {
                    project.worktree_for_id(tree, cx).is_none()
                        && project.visible_worktrees(cx).count() == 1
                }));
            }
            Change::Restricted | Change::Retrusted => {
                trust.update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                    if change == Change::Retrusted {
                        trust.trust(
                            &store,
                            [PathTrust::Worktree(tree)].into_iter().collect(),
                            cx,
                        );
                    }
                });
            }
            Change::Cursor | Change::DynamicCursor | Change::DynamicEdit => {
                cx.update(|window, cx| {
                    change_document(&workspace, change == Change::DynamicEdit, window, cx)
                });
            }
        }
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let valid = matches!(
            change,
            Change::None | Change::Cursor | Change::ForeignUpdate
        );
        let session = workspace.read_with(cx, |workspace, cx| {
            let session = workspace
                .panel::<DebugPanel>(cx)
                .expect("debugger")
                .read(cx)
                .active_session();
            assert_eq!(
                workspace.running_task(cx).is_some(),
                !debug && valid,
                "{change:?}"
            );
            assert_eq!(
                inventory.read(cx).last_scheduled_scenario().is_some(),
                debug && valid,
                "{change:?}"
            );
            assert_eq!(session.is_some(), debug && valid, "{change:?}");
            let dap = project.read(cx).dap_store();
            assert_eq!(dap.read(cx).sessions().count(), usize::from(debug && valid));
            session.map(|session| session.read(cx).session(cx))
        });
        if let Some(session) = session {
            assert_eq!(
                session.read_with(cx, |session, cx| session
                    .worktree()
                    .map(|tree| tree.read(cx).id())),
                Some(tree)
            );
            session.update(cx, |session, cx| session.shutdown(cx)).await;
            if matches!(change, Change::None | Change::ForeignUpdate) {
                cx.run_until_parked();
                inventory.read_with(cx, |inventory, _| {
                    let recent = inventory.last_scheduled_scenario().expect("recent launch");
                    assert!(matches!(
                        &recent.source,
                        TaskSourceKind::Worktree { id, directory_in_worktree, .. }
                            if *id == tree && directory_in_worktree.as_ref() == rel_path(".zed")
                    ));
                });
                cx.dispatch_action(ChooseDebugConfiguration);
                cx.run_until_parked();
                let modal = workspace
                    .read_with(cx, |workspace, cx| {
                        workspace.active_modal::<NewProcessModal>(cx)
                    })
                    .expect("reopen chooser");
                modal.update(cx, |modal, cx| {
                    assert_eq!(
                        modal.debug_picker_candidate_subtitles(cx),
                        [path!(".zed/debug.json")],
                        "an unchanged configuration should appear once and keep its source",
                    );
                });
                cx.dispatch_action(menu::Cancel);
                cx.run_until_parked();
            }
        }
    }

    #[gpui::test]
    async fn chooser_snapshot_debug_preserves_current_target(cx: &mut TestAppContext) {
        check_chooser(Change::None, true, cx).await;
    }

    #[gpui::test]
    async fn native_configuration_task_confirmation_ignores_foreign_updates(
        cx: &mut TestAppContext,
    ) {
        check_chooser(Change::ForeignUpdate, false, cx).await;
    }

    #[gpui::test]
    async fn native_configuration_debug_confirmation_ignores_foreign_updates(
        cx: &mut TestAppContext,
    ) {
        check_chooser(Change::ForeignUpdate, true, cx).await;
    }

    fn configuration_source(tree: WorktreeId, directory: &str) -> TaskSourceKind {
        TaskSourceKind::Worktree {
            id: tree,
            directory_in_worktree: rel_path(directory).into(),
            id_base: "local worktree debug scenarios".into(),
        }
    }

    #[gpui::test]
    async fn native_configuration_removed_debug_file_does_not_reveal_foreign_entries(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (tree, inventory) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                inventory(workspace, cx).expect("inventory"),
            )
        });
        inventory.update(cx, |inventory, _| {
            let location = |directory: &'static str| {
                project::task_store::TaskSettingsLocation::Worktree(settings::SettingsLocation {
                    worktree_id: tree,
                    path: rel_path(directory),
                })
            };
            inventory
                .update_file_based_scenarios(
                    location(".vscode"),
                    Some(r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch"}]"#),
                )
                .expect("foreign update");
            inventory
                .update_file_based_scenarios(location(".zed"), None)
                .expect("removed native file");
        });
        cx.dispatch_action(ChooseDebugConfiguration);
        cx.run_until_parked();
        let modal = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<NewProcessModal>(cx)
                .expect("debug chooser")
        });
        let subtitles = modal.update(cx, |modal, cx| modal.debug_picker_candidate_subtitles(cx));
        assert!(subtitles.is_empty(), "{subtitles:?}");
        assert!(modal.read_with(cx, |modal, cx| modal.debug_picker_is_empty(cx)));
    }

    #[gpui::test]
    async fn native_configuration_selection_checks_the_directory_even_with_identical_roots(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (tree, selection) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                tasks_ui::TaskSelection::capture(workspace, cx),
            )
        });
        cx.update(|_, cx| {
            for folder in [".vscode", "module/.vscode", "other"] {
                assert!(!selection.confirm(
                    Some(tree),
                    &configuration_source(tree, folder),
                    false,
                    cx
                ));
            }
            assert!(selection.confirm(
                Some(tree),
                &configuration_source(tree, "module/.zed"),
                false,
                cx
            ));
        });
    }

    #[gpui::test]
    async fn native_configuration_cannot_edit_an_obsolete_source(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (tree, panel, fs) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                workspace.panel::<DebugPanel>(cx).expect("debugger"),
                workspace.project().read(cx).fs().as_fake(),
            )
        });
        let file = r#"[{"adapter":"fake-adapter","label":"Shop","request":"launch"}]"#;
        fs.insert_tree(
            path!("/project/module"),
            json!({
                ".vscode": { "launch.json": "{}", "debug.json": file },
                ".zed": { "debug.json": file }
            }),
        )
        .await;
        cx.run_until_parked();
        let open = |directory: &str, cx: &mut VisualTestContext| {
            panel.update_in(cx, |panel, window, cx| {
                panel.go_to_scenario_definition(
                    configuration_source(tree, directory),
                    serde_json::from_value(
                        json!({"adapter":"fake-adapter","label":"Shop","request":"launch"}),
                    )
                    .expect("scenario"),
                    tree,
                    window,
                    cx,
                )
            })
        };
        open("module/.zed", cx).await.expect("native definition");
        cx.run_until_parked();
        let active = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_project_path(cx).expect("editor").path
            })
        };
        assert_eq!(active(cx).as_ref(), rel_path("module/.zed/debug.json"));
        let denied = open("module/.vscode", cx).await;
        cx.run_until_parked();
        assert_eq!(active(cx).as_ref(), rel_path("module/.zed/debug.json"));
        assert!(denied.is_err());
    }

    #[gpui::test]
    async fn native_configuration_cannot_launch_an_obsolete_source(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (started, _adapter) = watch_adapter(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let tree = workspace
                .active_project_path(cx)
                .expect("source")
                .worktree_id;
            let selection = tasks_ui::TaskSelection::capture(workspace, cx);
            workspace
                .panel::<DebugPanel>(cx)
                .expect("debugger")
                .update(cx, |panel, cx| {
                    panel.start_selected_session(
                        serde_json::from_value(
                            json!({"adapter":"fake-adapter","label":"Shop","request":"launch"}),
                        )
                        .expect("scenario"),
                        project::DebugScenarioContext {
                            worktree_id: Some(tree),
                            ..Default::default()
                        },
                        Some((selection, configuration_source(tree, ".vscode"))),
                        window,
                        cx,
                    );
                });
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .read(cx)
                    .sessions()
                    .count(),
                0
            );
        });
        cx.run_until_parked();
        assert!(!started.get());
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                inventory(workspace, cx)
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn chooser_snapshot_recent_debug_uses_the_new_selection(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        let (tree, fs) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .worktree_id,
                workspace.project().read(cx).fs().as_fake(),
            )
        });
        fs.insert_tree(path!("/project"), json!({"another.go": "package main\n"}))
            .await;
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| install_dynamic_targets(workspace, cx));
        for (filename, expected) in [("main.go", "1"), ("main.go", "2"), ("another.go", "1")] {
            if filename != "main.go" {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_path((tree, rel_path(filename)), None, true, window, cx)
                    })
                    .await
                    .expect("second file in the same module");
                cx.run_until_parked();
            } else if expected == "2" {
                cx.update(|window, cx| change_document(&workspace, false, window, cx));
            }
            cx.dispatch_action(ChooseDebugConfiguration);
            cx.run_until_parked();
            let chooser = workspace
                .read_with(cx, |workspace, cx| {
                    workspace.active_modal::<NewProcessModal>(cx)
                })
                .expect("debug configurations");
            chooser.update(cx, |modal, cx| {
                assert_eq!(
                    modal.debug_picker_candidate_subtitles(cx),
                    [path!(".zed/debug.json")]
                );
            });
            cx.dispatch_action(menu::Confirm);
            cx.run_until_parked();
            let session = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .panel::<DebugPanel>(cx)
                    .expect("debugger")
                    .read(cx)
                    .active_session()
                    .expect("debugging")
                    .read(cx)
                    .session(cx)
            });
            session.read_with(cx, |session, _| {
                assert_eq!(
                    session
                        .task_context()
                        .task_variables
                        .get(&task::VariableName::Row),
                    Some(expected)
                );
                assert_eq!(
                    session
                        .task_context()
                        .task_variables
                        .get(&task::VariableName::Filename),
                    Some(filename)
                );
            });
            session.update(cx, |session, cx| session.shutdown(cx)).await;
            cx.run_until_parked();
        }
    }
    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_replaced_scenario(cx: &mut TestAppContext) {
        check_chooser(Change::Replaced, true, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_deleted_scenario(cx: &mut TestAppContext) {
        check_chooser(Change::Deleted, true, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_debug_does_not_fall_back_to_another_root(cx: &mut TestAppContext) {
        check_chooser(Change::RemovedRoot, true, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_revocation(cx: &mut TestAppContext) {
        check_chooser(Change::Restricted, true, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_retrust(cx: &mut TestAppContext) {
        check_chooser(Change::Retrusted, true, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_task_rejects_retrust(cx: &mut TestAppContext) {
        check_chooser(Change::Retrusted, false, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_task_rejects_replacement(cx: &mut TestAppContext) {
        check_chooser(Change::Replaced, false, cx).await;
    }
    #[gpui::test]
    async fn chooser_snapshot_static_task_accepts_cursor_motion(cx: &mut TestAppContext) {
        check_chooser(Change::Cursor, false, cx).await;
    }

    #[gpui::test]
    async fn chooser_snapshot_static_debug_accepts_cursor_motion(cx: &mut TestAppContext) {
        check_chooser(Change::Cursor, true, cx).await;
    }

    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_stale_selection(cx: &mut TestAppContext) {
        check_chooser(Change::DynamicCursor, true, cx).await;
    }

    #[gpui::test]
    async fn chooser_snapshot_task_rejects_stale_selection(cx: &mut TestAppContext) {
        check_chooser(Change::DynamicCursor, false, cx).await;
    }

    #[gpui::test]
    async fn chooser_snapshot_debug_rejects_stale_document(cx: &mut TestAppContext) {
        check_chooser(Change::DynamicEdit, true, cx).await;
    }

    #[gpui::test]
    async fn chooser_snapshot_pinned_debug_rechecks_selection_during_resolution(
        cx: &mut TestAppContext,
    ) {
        let (workspace, toolbar, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        workspace.update(cx, |workspace, cx| install_dynamic_targets(workspace, cx));
        select_shop(&workspace, true, cx);
        toolbar.update_in(cx, |bar, window, cx| {
            bar.launch(Launch::Selected(NewProcessMode::Debug), window, cx);
            assert!(bar.pending.is_some());
            change_document(&workspace, false, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                inventory(workspace, cx)
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none()
            );
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .read(cx)
                    .sessions()
                    .count(),
                0
            );
        });
    }

    #[gpui::test]
    async fn chooser_snapshot_explicit_missing_root_cannot_start_on_the_surviving_root(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        workspace.update_in(cx, |workspace, window, cx| {
            let missing = WorktreeId::from_proto(5001);
            let project = workspace.project().read(cx);
            assert!(project.worktree_for_id(missing, cx).is_none());
            assert_eq!(project.visible_worktrees(cx).count(), 1);
            workspace.start_debug_session(
                serde_json::from_value(
                    json!({"adapter":"fake-adapter","label":"Gone","request":"launch"}),
                )
                .expect("scenario"),
                Default::default(),
                None,
                Some(missing),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .read(cx)
                    .sessions()
                    .count(),
                0
            );
            assert!(
                inventory(workspace, cx)
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none()
            );
        });
    }

    fn watch_adapter(cx: &mut TestAppContext) -> (Rc<Cell<bool>>, gpui::Subscription) {
        let started = Rc::new(Cell::new(false));
        let sessions = project::debugger::test::intercept_debug_sessions(cx, {
            let started = started.clone();
            move |_| started.set(true)
        });
        (started, sessions)
    }

    fn start_fake_session(
        workspace: &Workspace,
        tree: WorktreeId,
        window: &mut Window,
        cx: &mut App,
    ) {
        workspace
            .panel::<DebugPanel>(cx)
            .expect("debug panel")
            .update(cx, |panel, cx| {
                panel.start_session(
                    serde_json::from_value(
                        json!({"adapter":"fake-adapter","label":"Shop","request":"launch"}),
                    )
                    .expect("scenario"),
                    Default::default(),
                    None,
                    Some(tree),
                    window,
                    cx,
                );
            });
    }

    #[gpui::test]
    async fn chooser_snapshot_pending_adapter_rechecks_the_worktree(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (started, _sessions) = watch_adapter(cx);
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let (session, pending) = project.update(cx, |project, cx| {
            let worktree = project.visible_worktrees(cx).next().expect("root");
            let tree = worktree.read(cx).id();
            let result = project.dap_store().update(cx, |store, cx| {
                let definition = dap::adapters::DebugTaskDefinition {
                    label: "Shop".into(),
                    adapter: dap::adapters::DebugAdapterName("fake-adapter".into()),
                    config: json!({"request":"launch"}),
                    tcp_connection: None,
                };
                let session = store.new_session(
                    Some(definition.label.clone()),
                    definition.adapter.clone(),
                    Default::default(),
                    None,
                    Default::default(),
                    cx,
                );
                let pending = store.boot_session(session.clone(), definition, worktree, cx);
                (session, pending)
            });
            project.remove_worktree(tree, cx);
            result
        });
        let result = pending.await;
        session.update(cx, |session, cx| session.shutdown(cx)).await;
        cx.run_until_parked();
        assert!(!started.get(), "a removed root reached the fake adapter");
        assert!(result.is_err());
        assert!(project.read_with(cx, |project, cx| {
            project.dap_store().read(cx).sessions().next().is_none()
        }));
    }

    #[gpui::test]
    async fn chooser_snapshot_pending_session_rechecks_access_and_cleans_up(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (started, _sessions) = watch_adapter(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let tree = workspace
                .active_project_path(cx)
                .expect("source")
                .worktree_id;
            let project = workspace.project().clone();
            let store = project.read(cx).worktree_store();
            start_fake_session(workspace, tree, window, cx);
            assert_eq!(project.read(cx).dap_store().read(cx).sessions().count(), 1);
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        cx.run_until_parked();
        assert!(!started.get(), "revoked during session registration");
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                inventory(workspace, cx)
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none(),
                "revoked session remained available for rerun"
            );
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .read(cx)
                    .sessions()
                    .count(),
                0
            );
        });
    }

    #[gpui::test]
    async fn chooser_snapshot_untrusted_fake_project_cannot_register_a_session(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(path!("/restricted"), json!({"main.go": ""}))
            .await;
        let project = project::Project::test(fs, [path!("/restricted").as_ref()], cx).await;
        let window = crate::tests::init_test_workspace(&project, cx).await;
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {
            panic!("untrusted project launched")
        });
        window
            .update(cx, |multi, window, cx| {
                let project = project.read(cx);
                let tree = project
                    .visible_worktrees(cx)
                    .next()
                    .expect("root")
                    .read(cx)
                    .id();
                assert!(
                    TrustedWorktrees::try_get_global(cx)
                        .expect("trust")
                        .read(cx)
                        .worktree_trust_version(&project.worktree_store(), tree, cx)
                        .is_none()
                );
                let workspace = multi.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    start_fake_session(workspace, tree, window, cx);
                });
            })
            .expect("workspace");
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(project.dap_store().read(cx).sessions().count(), 0);
            assert!(
                project
                    .task_store()
                    .read(cx)
                    .task_inventory()
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn chooser_snapshot_pending_task_rechecks_the_caret_after_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        workspace.update(cx, |workspace, cx| {
            install_dynamic_targets(workspace, cx);
            workspace.set_terminal_provider(Provider::default());
        });
        for change in [Change::DynamicCursor, Change::DynamicEdit, Change::None] {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    tasks_ui::toggle_modal(workspace, None, window, cx)
                })
                .await;
            cx.run_until_parked();
            let picker = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<tasks_ui::TasksModal>(cx)
                    .expect("standalone picker")
                    .read(cx)
                    .picker
                    .clone()
            });
            picker.update_in(cx, |picker, window, cx| {
                assert_eq!(picker.delegate.match_count(), 1);
                picker.delegate.confirm(false, window, cx);
                if change != Change::None {
                    change_document(&workspace, change == Change::DynamicEdit, window, cx);
                }
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert_eq!(
                    workspace.running_task(cx).is_some(),
                    change == Change::None,
                    "{change:?}"
                );
            });
        }
    }

    #[gpui::test]
    async fn chooser_snapshot_pending_session_respects_an_explicit_stop(cx: &mut TestAppContext) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let (started, _sessions) = watch_adapter(cx);
        let stopping = workspace.update_in(cx, |workspace, window, cx| {
            let tree = workspace
                .active_project_path(cx)
                .expect("source")
                .worktree_id;
            start_fake_session(workspace, tree, window, cx);
            let session = workspace
                .project()
                .read(cx)
                .dap_store()
                .read(cx)
                .sessions()
                .next()
                .expect("pending session")
                .clone();
            session.update(cx, |session, cx| session.shutdown(cx))
        });
        stopping.await;
        cx.run_until_parked();
        assert!(!started.get());
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                inventory(workspace, cx)
                    .expect("inventory")
                    .read(cx)
                    .last_scheduled_scenario()
                    .is_none(),
                "cancelled session remained available for rerun"
            );
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .read(cx)
                    .sessions()
                    .count(),
                0
            );
        });
    }

    #[gpui::test]
    async fn run_toolbar_choosers_and_context_do_not_run_the_selected_task(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        select_shop(&workspace, false, cx);
        for (action, expected) in [
            (
                "debugger::DebugSelectedConfiguration",
                NewProcessMode::Debug,
            ),
            ("debugger::ChooseRunConfiguration", NewProcessMode::Task),
            ("debugger::ChooseDebugConfiguration", NewProcessMode::Debug),
            ("debugger::RunContextConfiguration", NewProcessMode::Task),
            ("debugger::DebugContextConfiguration", NewProcessMode::Debug),
        ] {
            dispatch(action, cx);
            workspace.update_in(cx, |workspace, window, cx| {
                let modal = workspace
                    .active_modal::<NewProcessModal>(cx)
                    .expect("configuration picker");
                assert_eq!(modal.read(cx).mode(), expected, "{action}");
                assert!(workspace.running_task(cx).is_none());
                assert!(workspace.hide_modal(window, cx));
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn run_toolbar_context_runs_only_the_enclosing_declaration(cx: &mut TestAppContext) {
        check_context_launch(None, cx).await;
    }

    #[gpui::test]
    async fn run_toolbar_context_rejects_a_replaced_task_provider(cx: &mut TestAppContext) {
        check_context_launch(Some(NewProcessMode::Task), cx).await;
    }

    #[gpui::test]
    async fn run_toolbar_context_rejects_a_replaced_debug_provider(cx: &mut TestAppContext) {
        check_context_launch(Some(NewProcessMode::Debug), cx).await;
    }

    async fn check_context_launch(replace: Option<NewProcessMode>, cx: &mut TestAppContext) {
        use project::task_inventory::ContextProviderWithTasks;

        let (workspace, toolbar, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let provider = Provider::default();
        let editor = workspace.update(cx, |workspace, cx| {
            workspace.set_terminal_provider(provider);
            workspace
                .active_item_as::<editor::Editor>(cx)
                .expect("editor")
        });
        select_shop(&workspace, true, cx);
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        cx.update(|_, cx| {
            dap::DapRegistry::global(cx)
                .add_locator(Arc::new(project::debugger::locators::go::GoLocator));
        });
        let language = language::Language::new(
            language::LanguageConfig {
                name: "Test Go".into(),
                debuggers: ["fake-adapter".into()].into_iter().collect(),
                ..Default::default()
            },
            Some(tree_sitter_go::LANGUAGE.into()),
        )
            .with_runnable_query(r#"((function_declaration name: (identifier) @run) @_decl (#eq? @run "main") (#set! tag go-main))"#)
            .expect("Go runnable")
            .with_context_provider(Some(Arc::new(ContextProviderWithTasks::new(
                task::TaskTemplates(vec![TaskTemplate {
                    label: "Run main".into(),
                    command: "go".into(),
                    args: vec!["run".into(), ".".into()],
                    tags: vec!["go-main".into()],
                    ..Default::default()
                }]),
            ))));
        let buffer = editor.read_with(cx, |editor, cx| editor.active_buffer(cx).expect("buffer"));
        buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(Arc::new(language)), cx)
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.move_down(&zed_actions::editor::MoveDown, window, cx);
            editor.refresh_runnables(Some(buffer.read(cx).remote_id()), window, cx);
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        if let Some(mode) = replace {
            toolbar.update_in(cx, |toolbar, window, cx| {
                toolbar.launch(Launch::Context(mode), window, cx);
                assert!(toolbar.pending.is_some());
                buffer.update(cx, |buffer, cx| {
                    let previous = buffer.language().expect("initial language").clone();
                    let version = buffer.version();
                    let replacement = language::Language::new(
                        language::LanguageConfig {
                            name: previous.name(),
                            debuggers: ["fake-adapter".into()].into_iter().collect(),
                            ..Default::default()
                        },
                        Some(tree_sitter_go::LANGUAGE.into()),
                    )
                    .with_context_provider(Some(Arc::new(
                        ContextProviderWithTasks::new(task::TaskTemplates(Vec::new())),
                    )));
                    assert_ne!(previous.id(), replacement.id());
                    buffer.set_language(Some(Arc::new(replacement)), cx);
                    assert_eq!(buffer.version(), version);
                });
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.running_task(cx).is_none());
                assert!(
                    inventory(workspace, cx)
                        .expect("inventory")
                        .read(cx)
                        .last_scheduled_scenario()
                        .is_none()
                );
                assert!(
                    workspace
                        .project()
                        .read(cx)
                        .dap_store()
                        .read(cx)
                        .sessions()
                        .next()
                        .is_none()
                );
                assert!(workspace.active_modal::<NewProcessModal>(cx).is_none());
            });
            return;
        }
        dispatch("debugger::RunContextConfiguration", cx);
        let run = workspace.read_with(cx, |workspace, cx| {
            workspace.running_task(cx).expect("context task")
        });
        assert_eq!(run.label, "Run main");
        assert!(toolbar.read_with(cx, |bar, _| bar.selected.as_ref().is_some_and(Pin::debug)));
        dispatch("debugger::DebugContextConfiguration", cx);
        let session = toolbar.read_with(cx, |bar, cx| {
            let session = bar.active_session(cx).expect("context debug session");
            let session = session.read(cx).session(cx);
            assert_eq!(session.read(cx).label().as_deref(), Some("Run main"));
            session
        });
        session.update(cx, |session, cx| session.shutdown(cx)).await;
        cx.run_until_parked();
        editor.update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.move_down(&zed_actions::editor::MoveDown, window, cx);
        });
        dispatch("debugger::RunContextConfiguration", cx);
        workspace.read_with(cx, |workspace, cx| {
            let picker = workspace
                .active_modal::<NewProcessModal>(cx)
                .expect("no nearby task");
            assert_eq!(picker.read(cx).mode(), NewProcessMode::Task);
            assert_eq!(
                workspace.running_task(cx).expect("unchanged task").run_id,
                run.run_id
            );
        });
    }

    #[gpui::test]
    async fn run_toolbar_same_label_dispatches_by_mode_and_stops_only_the_confirmed_run(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, mut visual) = editor_fixture(cx).await;
        let cx = &mut visual;
        let provider = Provider::default();
        workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone())
        });
        let _sessions = project::debugger::test::intercept_debug_sessions(cx, |_| {});
        select_shop(&workspace, false, cx);
        assert!(workspace.read_with(cx, |workspace, cx| workspace.running_task(cx).is_none()));
        dispatch("debugger::RunSelectedConfiguration", cx);
        let first = workspace.read_with(cx, |workspace, cx| {
            let task = workspace.running_task(cx).expect("normal task");
            assert_eq!(task.label, "Shop");
            assert!(
                workspace
                    .panel::<DebugPanel>(cx)
                    .expect("panel")
                    .read(cx)
                    .active_session()
                    .is_none()
            );
            task.run_id
        });
        dispatch("debugger::StopActiveExecution", cx);
        assert_eq!(provider.0.get(), 1);
        dispatch("debugger::RunSelectedConfiguration", cx);
        let second = workspace.read_with(cx, |workspace, cx| {
            workspace.running_task(cx).expect("second run").run_id
        });
        assert_ne!(first, second);
        select_shop(&workspace, true, cx);
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace
                .panel::<DebugPanel>(cx)
                .expect("panel")
                .read(cx)
                .active_session()
                .is_none()
        }));
        dispatch("debugger::DebugSelectedConfiguration", cx);
        let session = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.running_task(cx).expect("still running").run_id,
                second
            );
            workspace
                .panel::<DebugPanel>(cx)
                .expect("panel")
                .read(cx)
                .active_session()
                .expect("debug session")
                .read(cx)
                .session(cx)
        });
        dispatch("debugger::StopActiveExecution", cx);
        assert!(cx.has_pending_prompt());
        assert_eq!(provider.0.get(), 1);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                task(1, "replacement").task.expect("replacement"),
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_ne!(
            workspace.read_with(cx, |workspace, cx| workspace
                .running_task(cx)
                .expect("replacement")
                .run_id),
            second
        );
        cx.simulate_prompt_answer(ui::t("Stop Task"));
        cx.run_until_parked();
        assert_eq!(
            provider.0.get(),
            1,
            "replacement run must not inherit confirmation"
        );
        assert!(!session.read_with(cx, |session, _| session.is_terminated()));
        session.update(cx, |session, cx| session.shutdown(cx)).await;
    }

    async fn toolbar_fixture(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<RunToolbar>, gpui::VisualTestContext) {
        struct Host(Entity<RunToolbar>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                h_flex().w(px(180.)).child(self.0.clone())
            }
        }
        crate::tests::init_test(cx);
        let project = project::Project::test(project::FakeFs::new(cx.executor()), [], cx).await;
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        let toolbar = workspace
            .read_with(cx, |multi, cx| {
                multi
                    .workspace()
                    .read(cx)
                    .debugger_provider()?
                    .run_toolbar()?
                    .downcast::<RunToolbar>()
                    .ok()
            })
            .expect("workspace")
            .expect("run toolbar");
        let window = cx.open_window(gpui::size(px(480.), px(200.)), |_, _| Host(toolbar.clone()));
        (
            toolbar,
            gpui::VisualTestContext::from_window(window.into(), cx),
        )
    }

    #[gpui::test]
    async fn run_toolbar_keeps_both_launch_modes_and_explains_busy_state(
        cx: &mut gpui::TestAppContext,
    ) {
        let (toolbar, mut visual) = toolbar_fixture(cx).await;
        let cx = &mut visual;
        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("f10", RunSelectedConfiguration, None),
                gpui::KeyBinding::new("shift-f9", ChooseDebugConfiguration, None),
            ]);
        });
        cx.simulate_accessibility_activation();
        for (width, busy) in [(480., false), (1440., false), (480., true)] {
            cx.simulate_resize(gpui::size(px(width), px(200.)));
            toolbar.update(cx, |bar, cx| {
                let mut pin = task(1, "check").pin;
                pin.title = "检查当前工程的服务集成测试及所有依赖项".into();
                bar.selected = Some(pin);
                bar.pending = busy.then(|| Task::ready(()));
                cx.notify();
            });
            cx.run_until_parked();
            let run = cx.debug_bounds("ICON-PlayFilled").expect("run action");
            let debug = cx.debug_bounds("ICON-Debug").expect("debug action");
            assert!(run.right() <= debug.left() && debug.right() <= px(180.));
            cx.update(|window, cx| {
                let tree = window.debug_a11y_tree_json().expect("accessibility tree");
                let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
                let nodes = tree["nodes"].as_object().expect("toolbar nodes");
                let trigger = nodes
                    .values()
                    .find(|node| node["aria"]["label"] == ui::t("Select Run Configuration"))
                    .expect("named configuration picker");
                assert_eq!(
                    trigger["aria"]["value"],
                    "检查当前工程的服务集成测试及所有依赖项"
                );
                assert_eq!(
                    trigger["aria"]["description"].as_str(),
                    busy.then(|| ui::t("Loading run configurations"))
                );
                for (label, action) in [
                    (ui::t("Run"), &RunSelectedConfiguration as &dyn Action),
                    (
                        ui::t("Choose Debug Configuration"),
                        &ChooseDebugConfiguration,
                    ),
                ] {
                    let button = nodes
                        .values()
                        .find(|node| node["aria"]["label"] == label)
                        .expect("launch mode button");
                    let shortcut = ui::KeyBinding::for_action(action, cx)
                        .keyboard_shortcut_text(window, cx)
                        .expect("bound action");
                    assert_eq!(
                        button["aria"]["keyboard_shortcut"].as_str(),
                        Some(shortcut.as_ref())
                    );
                }
            });
        }
    }

    #[derive(Clone, Default)]
    struct Provider(Rc<Cell<usize>>);
    impl RunningTaskControl for Provider {
        fn can_stop(&self, _: &App) -> bool {
            true
        }
        fn stop(&self, _: &mut App) -> bool {
            self.0.set(self.0.get() + 1);
            true
        }
    }
    impl TerminalProvider for Provider {
        fn spawn(
            &self,
            _: task::SpawnInTerminal,
            _: &mut Window,
            _: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            Task::ready(None)
        }
        fn spawn_tracked(
            &self,
            _: task::SpawnInTerminal,
            launch: TaskLaunch,
            _: &mut Window,
            cx: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            launch.started(self.clone(), cx);
            cx.spawn(async |_| std::future::pending().await)
        }
    }
    #[gpui::test]
    async fn run_toolbar_press_cannot_stop_or_restart_a_replacement_run(
        cx: &mut gpui::TestAppContext,
    ) {
        let (toolbar, mut visual) = toolbar_fixture(cx).await;
        let cx = &mut visual;
        let workspace = toolbar.read_with(cx, |bar, _| bar.workspace.upgrade().expect("workspace"));
        workspace.update(cx, |workspace, cx| {
            toolbar.update(cx, |bar, cx| {
                bar.select(workspace, Some(task(1, "check").pin), cx)
            });
        });
        let provider = Provider::default();
        workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(provider.clone())
        });
        let launch = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.schedule_resolved_task(
                    TaskSourceKind::UserInput,
                    task(1, "check").task.expect("task"),
                    true,
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace.running_task(cx).expect("active task").run_id
            })
        };
        let mut run = launch(cx);
        for selector in ["ICON-Stop", "ICON-RotateCcw"] {
            let button = cx
                .debug_bounds(selector)
                .expect("active task control")
                .center();
            cx.simulate_mouse_down(button, gpui::MouseButton::Left, gpui::Modifiers::none());
            let replacement = launch(cx);
            assert_ne!(run, replacement);
            run = replacement;
            assert_eq!(
                button,
                cx.debug_bounds(selector)
                    .expect("replacement task")
                    .center()
            );
            cx.simulate_mouse_up(button, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(provider.0.get(), 0, "{selector}");
        }
        let stop = cx.debug_bounds("ICON-Stop").expect("stop");
        cx.simulate_click(stop.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(provider.0.get(), 1);
    }

    fn task(root: usize, command: &str) -> Candidate {
        let tree = WorktreeId::from_usize(root);
        let source = TaskSourceKind::Worktree {
            id: tree,
            directory_in_worktree: rel_path(".zed").into(),
            id_base: "tasks".into(),
        };
        let template = TaskTemplate {
            label: "Shop".into(),
            command: command.into(),
            ..Default::default()
        };
        let task = template
            .resolve_task(&source.to_id_base(), &TaskContext::default())
            .expect("valid command");
        Candidate {
            pin: Pin {
                title: "Shop".into(),
                tree,
                root: PathBuf::from(path!("/project")).into(),
                source,
                identity: Identity::Task {
                    template: Arc::new(template),
                    execution: Some((task.id.clone(), task.resolved.cwd.clone())),
                },
            },
            task: Some(task),
        }
    }

    #[test]
    fn run_toolbar_rejects_ambiguous_moved_and_replaced_targets() {
        let expected = task(1, "first").pin;
        assert!(unique(vec![task(2, "first"), task(1, "second")], &expected).is_none());
        assert!(unique(vec![task(1, "first"), task(1, "first")], &expected).is_none());
        let resolved =
            unique(vec![task(2, "first"), task(1, "first")], &expected).expect("matching project");
        assert_eq!(
            resolved.task.expect("task").resolved.command.as_deref(),
            Some("first")
        );
    }
}
