use crate::persistence::DebuggerPaneItem;
use crate::session::DebugSession;
use crate::session::running::RunningState;
use crate::session::running::breakpoint_list::BreakpointList;

use crate::{
    ClearAllBreakpoints, Continue, ContinueThread, CopyDebugAdapterArguments, Detach,
    FocusBreakpointList, FocusConsole, FocusFrames, FocusLoadedSources, FocusModules,
    FocusTerminal, FocusVariables, NewProcessModal, NewProcessMode, Pause, RerunSession,
    ShowExecutionPoint, SmartStepInto, StepInto, StepOut, StepOver, Stop, ToggleExpandItem,
    ToggleSessionPicker, ToggleThreadPicker, persistence, spawn_task_or_modal,
};
use anyhow::{Context as _, Result, anyhow};
use collections::IndexMap;
use dap::adapters::DebugAdapterName;
use dap::{DapRegistry, StartDebuggingRequestArguments};
use dap::{client::SessionId, debugger_settings::DebuggerSettings};
use editor::Editor;
use feature_flags::{FeatureFlag, FeatureFlagAppExt as _, PresenceFlag, register_feature_flag};
use gpui::{
    Action, Anchor, App, AsyncWindowContext, ClipboardItem, Context, DismissEvent, Entity,
    EntityId, EventEmitter, FocusHandle, Focusable, MouseButton, MouseDownEvent, Point,
    Subscription, Task, TaskExt, WeakEntity, anchored, deferred,
};

use itertools::Itertools as _;
use language::Buffer;
use project::debugger::session::{
    Session, SessionEndReason, SessionQuirks, SessionState, SessionStateEvent, ThreadId,
};
use project::java_context::TestRelation;
use project::{DebugScenarioContext, Fs, ProjectPath, TaskSourceKind, WorktreeId};
use project::{Project, debugger::session::ThreadStatus};
use rpc::proto::{self};
use settings::Settings;
use std::sync::Arc;
use task::{DebugScenario, SharedTaskContext};
use tasks_ui::TaskSelection;

use ui::{
    ButtonLike, ContextMenu, Divider, ElevationIndex, PopoverMenu, PopoverMenuHandle, SplitButton,
    Tab, TintColor, Tooltip, prelude::*,
};
use util::redact::redact_command;
use util::rel_path::{RelPath, RelPathBuf};
use util::{ResultExt, debug_panic, maybe};
use workspace::SplitDirection;
use workspace::item::SaveOptions;
use workspace::tasks::TaskSourceSnapshot;
use workspace::{
    DockData, Item, Pane, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};
use zed_actions::debug_panel::ToggleFocus;

pub struct DebuggerHistoryFeatureFlag;

#[derive(Clone)]
pub(crate) struct DebugLaunch {
    workspace: WeakEntity<Workspace>,
    pub(crate) tree: WorktreeId,
    source: TaskSourceSnapshot,
    selection: Option<(TaskSelection, TaskSourceKind)>,
    test_relation: Option<TestRelation>,
    uses_editor: bool,
}

impl DebugLaunch {
    pub(crate) fn uses_editor(scenario: &DebugScenario) -> bool {
        fn has_variable(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::Array(values) => values.iter().any(has_variable),
                serde_json::Value::Object(values) => values.values().any(has_variable),
                serde_json::Value::String(value) => value.split('$').skip(1).any(|suffix| {
                    let name = suffix
                        .strip_prefix('{')
                        .unwrap_or(suffix)
                        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                        .next()
                        .unwrap_or_default();
                    name.parse::<task::VariableName>()
                        .is_ok_and(|variable| TaskSelection::editor_variable(&variable))
                }),
                _ => false,
            }
        }

        // A named build can resolve against the current document's task provider.
        scenario.build.is_some() || has_variable(&scenario.config)
    }

    pub(crate) fn current(&self, project: &Project, cx: &App) -> bool {
        let Some(owner) = self.workspace.upgrade() else {
            return false;
        };
        let workspace = owner.read(cx);
        !workspace.persistence_suspended()
            && workspace.multi_workspace().is_none_or(|multi| {
                multi
                    .upgrade()
                    .is_some_and(|multi| multi.read(cx).workspace() == &owner)
            })
            && self.source.current(project, Some(self.tree), cx)
            && self
                .test_relation
                .as_ref()
                .is_none_or(|relation| relation.is_current(project, cx))
            && self.selection.as_ref().is_none_or(|(selection, kind)| {
                selection.current(
                    workspace,
                    project,
                    Some(self.tree),
                    kind,
                    self.uses_editor,
                    cx,
                )
            })
    }
}

impl FeatureFlag for DebuggerHistoryFeatureFlag {
    const NAME: &'static str = "debugger-history";
    type Value = PresenceFlag;
}
register_feature_flag!(DebuggerHistoryFeatureFlag);

const DEBUG_PANEL_KEY: &str = "DebugPanel";

struct DebugLayout {
    position: DockPosition,
    previous: DockData,
    automatic: DockData,
    focus: Option<gpui::WeakFocusHandle>,
    _watch: Subscription,
}

impl DebugLayout {
    fn unchanged(&self, workspace: &Workspace, cx: &App) -> bool {
        !workspace.is_agent_mode() && workspace.dock_state(self.position, cx) == self.automatic
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DebugTarget {
    state: EntityId,
    session: SessionId,
    pause: u64,
    thread: Option<ThreadId>,
    status: Option<ThreadStatus>,
    frame: Option<dap::StackFrameId>,
    building: bool,
    terminated: bool,
}

impl DebugTarget {
    pub(crate) fn new(state: &Entity<RunningState>, cx: &App) -> Self {
        let running = state.read(cx);
        let session = running.session().read(cx);
        Self {
            state: state.entity_id(),
            session: running.session_id(),
            pause: session.pause_generation(),
            thread: running.thread_id(),
            status: running.thread_status(cx),
            frame: running.selected_stack_frame_id(cx),
            building: session.is_building(),
            terminated: session.is_terminated(),
        }
    }

    pub(crate) fn current(
        self,
        panel: &WeakEntity<DebugPanel>,
        cx: &App,
    ) -> Option<Entity<RunningState>> {
        let session = panel.upgrade()?.read(cx).active_session()?;
        let state = session.read(cx).running_state();
        (Self::new(state, cx) == self).then(|| state.clone())
    }

    // GPUI keeps a pending mouse press by element ID across redraws. A newly
    // selected target must never inherit the release of a previous target.
    pub(crate) fn button_id(self, id: &'static str) -> ElementId {
        (ElementId::from(id), format!("{self:?}")).into()
    }
}

#[derive(Clone, Copy)]
struct DebugControl {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    action: &'static dyn Action,
    disabled: Option<&'static str>,
    invoke: fn(&mut RunningState, &mut Window, &mut Context<RunningState>),
}

impl DebugControl {
    fn handler(
        self,
        panel: WeakEntity<DebugPanel>,
        target: DebugTarget,
    ) -> impl Fn(&mut Window, &mut App) {
        move |window, cx| {
            if let Some(current) = target.current(&panel, cx) {
                current.update(cx, |state, cx| (self.invoke)(state, window, cx));
            }
        }
    }

    fn button(
        self,
        target: DebugTarget,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &Context<DebugPanel>,
    ) -> IconButton {
        let invoke = self.handler(cx.weak_entity(), target);
        let focus = focus.clone();
        let shortcut = ui::KeyBinding::for_action_in(self.action, &focus, cx)
            .keyboard_shortcut_text(window, cx);
        IconButton::toolbar(target.button_id(self.id), self.icon, self.label)
            .when(self.icon == IconName::Stop, |button| {
                button.icon_color(Color::Error)
            })
            .when_some(shortcut, |button, shortcut| {
                button.aria_keyshortcuts(shortcut)
            })
            .when_some(self.disabled, |button, reason| {
                button.disabled(true).aria_description(reason)
            })
            .tooltip(move |_, cx| {
                if let Some(reason) = self.disabled {
                    Tooltip::with_meta_in(self.label, Some(self.action), reason, &focus, cx)
                } else {
                    Tooltip::for_action_in(self.label, self.action, &focus, cx)
                }
            })
            .on_click(move |_, window, cx| invoke(window, cx))
    }

    fn entry(self, panel: WeakEntity<DebugPanel>, target: DebugTarget) -> ui::ContextMenuEntry {
        ui::ContextMenuEntry::new(self.label)
            .icon(self.icon)
            .handler_for_action(self.action.boxed_clone(), self.handler(panel, target))
            .when_some(self.disabled, |entry, reason| {
                entry.disabled_with_reason(reason)
            })
    }
}

pub struct DebugPanel {
    layout: Option<DebugLayout>,
    active_session: Option<Entity<DebugSession>>,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    toolbar_focus: FocusHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    debug_scenario_scheduled_last: bool,
    last_reviewed_test: Option<(DebugScenario, WorktreeId, TestRelation)>,
    pub(crate) sessions_with_children:
        IndexMap<Entity<DebugSession>, Vec<WeakEntity<DebugSession>>>,
    pub(crate) thread_picker_menu_handle: PopoverMenuHandle<ContextMenu>,
    pub(crate) session_picker_menu_handle: PopoverMenuHandle<ContextMenu>,
    fs: Arc<dyn Fs>,
    is_zoomed: bool,
    _subscriptions: [Subscription; 2],
    breakpoint_list: Entity<BreakpointList>,
}

impl DebugPanel {
    pub fn new(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let project = workspace.project().clone();
            let focus_handle = cx.focus_handle();
            let thread_picker_menu_handle = PopoverMenuHandle::default();
            let session_picker_menu_handle = PopoverMenuHandle::default();

            let focus_subscription = cx.on_focus(
                &focus_handle,
                window,
                |this: &mut DebugPanel, window, cx| {
                    this.focus_active_item(window, cx);
                },
            );

            let breakpoint_subscription =
                cx.observe(&project.read(cx).breakpoint_store(), |_, _, cx| {
                    cx.notify();
                });

            Self {
                layout: None,
                sessions_with_children: Default::default(),
                active_session: None,
                focus_handle,
                toolbar_focus: cx.focus_handle(),
                breakpoint_list: BreakpointList::new(
                    None,
                    workspace.weak_handle(),
                    &project,
                    window,
                    cx,
                ),
                project,
                workspace: workspace.weak_handle(),
                context_menu: None,
                fs: workspace.app_state().fs.clone(),
                thread_picker_menu_handle,
                session_picker_menu_handle,
                is_zoomed: false,
                _subscriptions: [focus_subscription, breakpoint_subscription],
                debug_scenario_scheduled_last: true,
                last_reviewed_test: None,
            }
        })
    }

    pub(crate) fn focus_active_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.active_session.clone() else {
            return;
        };
        let active_pane = session
            .read(cx)
            .running_state()
            .read(cx)
            .active_pane()
            .clone();
        active_pane.update(cx, |pane, cx| {
            pane.focus_active_item(window, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn sessions(&self) -> impl Iterator<Item = Entity<DebugSession>> {
        self.sessions_with_children.keys().cloned()
    }

    pub fn active_session(&self) -> Option<Entity<DebugSession>> {
        self.active_session.clone()
    }

    pub(crate) fn running_state(&self, cx: &mut App) -> Option<Entity<RunningState>> {
        self.active_session()
            .map(|session| session.read(cx).running_state().clone())
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn load(
        workspace: WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        cx.spawn(async move |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                let debug_panel = DebugPanel::new(workspace, window, cx);

                workspace.register_action(|workspace, _: &ClearAllBreakpoints, _, cx| {
                    workspace.project().read(cx).breakpoint_store().update(
                        cx,
                        |breakpoint_store, cx| {
                            breakpoint_store.clear_breakpoints(cx);
                        },
                    )
                });

                workspace.register_action(|workspace, _: &FocusBreakpointList, window, cx| {
                    if let Some(panel) = workspace.focus_panel::<DebugPanel>(window, cx) {
                        panel.update(cx, |panel, cx| {
                            panel.activate_item(DebuggerPaneItem::BreakpointList, window, cx);
                        });
                    }
                });

                let toolbar = crate::run_toolbar::RunToolbar::install(workspace, &debug_panel, cx);
                workspace.set_debugger_provider(DebuggerProvider(debug_panel.clone(), toolbar));
                cx.notify();

                debug_panel
            })
        })
    }

    pub fn start_session(
        &mut self,
        scenario: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_selected_session(
            scenario,
            DebugScenarioContext {
                task_context,
                worktree_id,
                active_buffer: active_buffer.as_ref().map(Entity::downgrade),
            },
            None,
            window,
            cx,
        )
    }

    pub(crate) fn start_selected_session(
        &mut self,
        scenario: DebugScenario,
        context: DebugScenarioContext,
        selection: Option<(TaskSelection, TaskSourceKind)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_session_with_review(scenario, context, selection, None, window, cx);
    }

    pub(crate) fn start_reviewed_java_test(
        &mut self,
        scenario: DebugScenario,
        tree: WorktreeId,
        relation: TestRelation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_session_with_review(
            scenario,
            DebugScenarioContext {
                worktree_id: Some(tree),
                ..Default::default()
            },
            None,
            Some(relation),
            window,
            cx,
        );
    }

    fn start_session_with_review(
        &mut self,
        scenario: DebugScenario,
        context: DebugScenarioContext,
        selection: Option<(TaskSelection, TaskSourceKind)>,
        test_relation: Option<TestRelation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if test_relation.as_ref().is_some_and(|relation| {
            scenario.adapter.as_ref() != dap::JAVA_JDT
                || !relation.is_current(self.project.read(cx), cx)
        }) {
            Self::target_changed(window, cx);
            return;
        }
        if selection
            .as_ref()
            .is_some_and(|(_, source)| !source.is_supported())
        {
            Self::target_changed(window, cx);
            return;
        }
        let DebugScenarioContext {
            task_context,
            active_buffer,
            worktree_id,
        } = context;
        let active_buffer = match active_buffer {
            Some(buffer) => {
                let Some(buffer) = buffer.upgrade() else {
                    Self::target_changed(window, cx);
                    return;
                };
                Some(buffer)
            }
            None => None,
        };
        let project = self.project.read(cx);
        let source = TaskSourceSnapshot::capture(project, cx);
        let tree = worktree_id
            .or_else(|| {
                active_buffer
                    .as_ref()?
                    .read(cx)
                    .file()
                    .map(|file| file.worktree_id(cx))
            })
            .or_else(|| {
                let mut trees = project.visible_worktrees(cx);
                let tree = trees.next()?.read(cx).id();
                trees.next().is_none().then_some(tree)
            });
        let Some(tree) = tree.filter(|tree| source.current(project, Some(*tree), cx)) else {
            Self::target_changed(window, cx);
            return;
        };
        if matches!(&selection, Some((_, TaskSourceKind::Worktree { id, .. })) if *id != tree) {
            Self::target_changed(window, cx);
            return;
        }
        let launch = DebugLaunch {
            workspace: self.workspace.clone(),
            tree,
            source,
            uses_editor: active_buffer.is_some()
                || matches!(&selection, Some((_, TaskSourceKind::UserInput))),
            selection,
            test_relation,
        };
        if scenario.adapter.as_ref() == dap::JAVA_JDT {
            let validated =
                project::debugger::java::validate_scenario(&scenario).and_then(|port| {
                    anyhow::ensure!(
                        project.is_local()
                            && !project.is_shared()
                            && project.worktree_for_id(tree, cx).is_some(),
                        "Java debugging requires an unshared local worktree"
                    );
                    Ok(port)
                });
            let port = match validated {
                Ok(value) => value,
                Err(error) => {
                    drop(window.prompt(
                        gpui::PromptLevel::Warning,
                        &error.to_string(),
                        None,
                        &[ui::t("OK")],
                        cx,
                    ));
                    return;
                }
            };
            if let Some(port) = port {
                let message = format!("{} 127.0.0.1:{port}", ui::t("Attach to this Java process?"));
                let answer = window.prompt(
                    gpui::PromptLevel::Warning,
                    &message,
                    Some(ui::t(
                        "The debugger can inspect and change this JVM. Stopping the session will only disconnect.",
                    )),
                    &[
                        gpui::PromptButton::new(ui::t("Attach")),
                        gpui::PromptButton::cancel(ui::t("Cancel")),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |panel, cx| {
                    if answer.await == Ok(0) {
                        panel
                            .update_in(cx, |panel, window, cx| {
                                if !launch.current(panel.project.read(cx), cx) {
                                    Self::target_changed(window, cx);
                                    return;
                                }
                                panel.start_approved_session(
                                    scenario,
                                    task_context,
                                    active_buffer,
                                    launch,
                                    window,
                                    cx,
                                )
                            })
                            .log_err();
                    }
                })
                .detach();
                return;
            }
        }
        self.start_approved_session(scenario, task_context, active_buffer, launch, window, cx);
    }

    fn target_changed(window: &mut Window, cx: &mut App) {
        drop(window.prompt(
            gpui::PromptLevel::Warning,
            ui::t("Task configuration or workspace access changed"),
            None,
            &[ui::t("OK")],
            cx,
        ));
    }

    fn start_approved_session(
        &mut self,
        scenario: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        launch: DebugLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dap_store = self.project.read(cx).dap_store();
        let Some(adapter) = DapRegistry::global(cx).adapter(&scenario.adapter) else {
            return;
        };
        let worktree_id = Some(launch.tree);
        let Some(worktree) = self.project.read(cx).worktree_for_id(launch.tree, cx) else {
            Self::target_changed(window, cx);
            return;
        };
        let quirks = SessionQuirks {
            compact: adapter.compact_child_session(),
            prefer_thread_name: adapter.prefer_thread_name(),
            ..Default::default()
        };
        let session = dap_store.update(cx, |dap_store, cx| {
            dap_store.new_session(
                Some(scenario.label.clone()),
                DebugAdapterName(scenario.adapter.clone()),
                task_context.clone(),
                None,
                quirks,
                cx,
            )
        });

        let task = cx.spawn_in(window, {
            let session = session.clone();
            let project = self.project.downgrade();
            async move |this, cx| {
                let build_launch = launch.clone();
                let test_relation = launch.test_relation.clone();
                let tree = launch.tree;
                let source = launch.source.clone();
                let history_source = launch
                    .selection
                    .as_ref()
                    .map(|(_, kind)| kind.clone())
                    .unwrap_or(TaskSourceKind::UserInput);
                let current = move |cx: &App| {
                    project
                        .upgrade()
                        .is_some_and(|project| launch.current(project.read(cx), cx))
                };
                anyhow::ensure!(
                    cx.update(|_, cx| current(cx))?,
                    "Task configuration or workspace access changed"
                );
                let debug_session =
                    Self::register_session(this.clone(), session.clone(), true, cx).await?;
                anyhow::ensure!(
                    cx.update(|_, cx| current(cx))?,
                    "Task configuration or workspace access changed"
                );
                let context = DebugScenarioContext {
                    active_buffer: active_buffer.as_ref().map(Entity::downgrade),
                    task_context,
                    worktree_id,
                };
                let definition = debug_session
                    .update_in(cx, |debug_session, window, cx| {
                        debug_session.running_state().update(cx, |running, cx| {
                            running.resolve_scenario(
                                scenario.clone(),
                                context.task_context.clone(),
                                active_buffer,
                                build_launch,
                                window,
                                cx,
                            )
                        })
                    })?
                    .await?;
                dap_store
                    .update(cx, |dap_store, cx| {
                        dap_store.boot_session_with_review(
                            session,
                            definition,
                            worktree,
                            test_relation.clone(),
                            current,
                            cx,
                        )
                    })
                    .await?;
                // A pending or failed launch must not replace the last runnable configuration.
                this.update(cx, |panel, cx| {
                    let project = panel.project.read(cx);
                    if !source.current(project, worktree_id, cx)
                        || test_relation
                            .as_ref()
                            .is_some_and(|relation| !relation.is_current(project, cx))
                    {
                        return;
                    }
                    if scenario.build.is_some() || scenario.adapter.as_ref() == dap::JAVA_JDT {
                        let running = debug_session.read(cx).running_state().clone();
                        running.update(cx, |running, _| {
                            running.scenario = Some(scenario.clone());
                            running.scenario_context = Some(context.clone());
                        });
                    }
                    panel.debug_scenario_scheduled_last = true;
                    // A reviewed method has a live project binding that a
                    // saved or shared debug configuration cannot represent.
                    panel.last_reviewed_test =
                        test_relation.map(|relation| (scenario.clone(), tree, relation));
                    if panel.last_reviewed_test.is_some() {
                        return;
                    }
                    if let Some(inventory) = panel
                        .project
                        .read(cx)
                        .task_store()
                        .read(cx)
                        .task_inventory()
                        .cloned()
                    {
                        inventory.update(cx, |inventory, _| {
                            inventory.scenario_scheduled(history_source, scenario, context);
                        });
                    }
                })
                .log_err();
                anyhow::Ok(())
            }
        });

        let boot_task = cx.spawn({
            let session = session.clone();

            async move |_, cx| {
                if let Err(error) = task.await {
                    let redacted_error = redact_command(&format!("{error:#}"));
                    log::error!("{redacted_error}");
                    session
                        .update(cx, |session, cx| {
                            session
                                .console_output(cx)
                                .unbounded_send(format!("error: {:#}", redacted_error))
                                .ok();
                            session.shutdown(cx)
                        })
                        .await;
                }
                anyhow::Ok(())
            }
        });

        session.update(cx, |session, _| match &mut session.state {
            SessionState::Booting(state_task) => {
                *state_task = Some(boot_task);
            }
            SessionState::Running(_) => {
                debug_panic!("Session state should be in building because we are just starting it");
            }
        });
    }

    pub(crate) fn rerun_last_session(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((scenario, tree, relation)) = self.last_reviewed_test.clone() {
            self.start_reviewed_java_test(scenario, tree, relation, window, cx);
            return;
        }
        let task_store = workspace.project().read(cx).task_store().clone();
        let Some(task_inventory) = task_store.read(cx).task_inventory() else {
            return;
        };
        let Some(recent) = task_inventory.read(cx).last_scheduled_scenario().cloned() else {
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        NewProcessModal::show(workspace, window, NewProcessMode::Debug, None, cx);
                    })
                    .ok();
            });
            return;
        };

        self.start_selected_session(
            recent.scenario,
            recent.context,
            Some((TaskSelection::capture(workspace, cx), recent.source)),
            window,
            cx,
        );
    }

    pub(crate) async fn register_session(
        this: WeakEntity<Self>,
        session: Entity<Session>,
        focus: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<Entity<DebugSession>> {
        let debug_session = register_session_inner(&this, session, cx).await?;

        let (workspace, prior) = this.update_in(cx, |this, window, cx| {
            // Registration prunes terminated sessions. Only the first live session
            // may capture the layout, immediately before it takes focus.
            let prior = this.workspace.upgrade().and_then(|workspace| {
                let workspace = workspace.read(cx);
                if this.layout.is_some()
                    || this.sessions_with_children.len() != 1
                    || workspace.is_agent_mode()
                {
                    return None;
                }
                let position = this.position(window, cx);
                let previous = workspace.dock_state(position, cx);
                let focus = window.focused(cx).map(|focus| focus.downgrade());
                Some((position, previous, focus))
            });
            if focus {
                this.activate_session(debug_session.clone(), window, cx);
            }

            (this.workspace.clone(), prior)
        })?;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<Self>(window, cx);
        })?;
        if let Some((position, previous, focus)) = prior {
            this.update_in(cx, |this, window, cx| {
                let Some(workspace) = this.workspace.upgrade() else {
                    return;
                };
                let workspace = workspace.read(cx);
                if this.position(window, cx) != position
                    || !workspace.is_panel_visible(cx.entity_id(), cx)
                {
                    return;
                }
                let automatic = workspace.dock_state(position, cx);
                let dock = workspace.dock_at_position(position).clone();
                let watch = cx.observe(&dock, |this, _, cx| {
                    // A peer can be closed or resized without selecting a different panel.
                    // Once edited, even reopening the debugger must not replay the snapshot.
                    let Some(layout) = &this.layout else { return };
                    if this
                        .workspace
                        .upgrade()
                        .is_none_or(|workspace| !layout.unchanged(workspace.read(cx), cx))
                    {
                        this.layout = None;
                    }
                });
                this.layout = Some(DebugLayout {
                    position,
                    previous,
                    automatic,
                    focus,
                    _watch: watch,
                });
            })?;
        }
        Ok(debug_session)
    }

    fn has_live_session(&self, cx: &App) -> bool {
        self.sessions_with_children
            .keys()
            .any(|session| !session.read(cx).session(cx).read(cx).is_terminated())
    }

    fn restore_debug_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_live_session(cx) {
            return;
        }
        let Some(layout) = self.layout.take() else {
            return;
        };
        if self.is_zoomed || self.position(window, cx) != layout.position {
            return;
        }
        let panel = cx.weak_entity();
        // Activating a dock calls back into the currently leased panel.
        window.defer(cx, move |window, cx| {
            let Some(panel) = panel.upgrade() else { return };
            let state = panel.read(cx);
            if state.has_live_session(cx)
                || state.is_zoomed
                || state.position(window, cx) != layout.position
            {
                return;
            }
            let focus = state.focus_handle.clone();
            let Some(workspace) = state.workspace.upgrade() else {
                return;
            };
            if !layout.unchanged(workspace.read(cx), cx)
                || !workspace.read(cx).is_panel_visible(panel.entity_id(), cx)
            {
                return;
            }
            let restore_focus = focus.contains_focused(window, cx);
            if layout.previous != layout.automatic {
                workspace.update(cx, |workspace, cx| {
                    workspace.restore_dock_state(layout.position, layout.previous, window, cx);
                });
            }
            if restore_focus && let Some(previous) = layout.focus.and_then(|focus| focus.upgrade())
            {
                previous.focus(window, cx);
            }
        });
    }

    pub(crate) fn handle_restart_request(
        &mut self,
        mut curr_session: Entity<Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        while let Some(parent_session) = curr_session.read(cx).parent_session().cloned() {
            curr_session = parent_session;
        }

        if !curr_session.update(cx, |session, cx| session.can_restart(cx)) {
            return;
        }
        let Some(worktree) = curr_session.read(cx).worktree() else {
            log::error!("Attempted to restart a non-running session");
            return;
        };

        let dap_store_handle = self.project.read(cx).dap_store();
        let label = curr_session.read(cx).label();
        let quirks = curr_session.read(cx).quirks();
        let adapter = curr_session.read(cx).adapter();
        if adapter.as_ref() == dap::JAVA_JDT {
            let Some(scenario) = curr_session.read(cx).java_scenario().cloned() else {
                // A service can have several concurrent instances. Only the
                // dashboard that owns this exact DAP session may replace it.
                if !crate::spring_dashboard::BootWorkspace::restart_session(
                    &self.workspace,
                    &curr_session,
                    window,
                    cx,
                ) {
                    Self::target_changed(window, cx);
                }
                return;
            };
            let test_relation = curr_session.read(cx).java_test_relation().cloned();
            if test_relation
                .as_ref()
                .is_some_and(|relation| !relation.is_current(self.project.read(cx), cx))
            {
                Self::target_changed(window, cx);
                return;
            }
            let tree = worktree.read(cx).id();
            let context = curr_session.read(cx).task_context().clone();
            let id = curr_session.read(cx).session_id();
            let stop = dap_store_handle.update(cx, |store, cx| {
                if store.session_by_id(id).is_some() {
                    store.shutdown_session(id, cx)
                } else {
                    Task::ready(Ok(()))
                }
            });
            cx.spawn_in(window, async move |panel, cx| {
                stop.await?;
                if !curr_session.update(cx, |session, cx| session.can_restart(cx)) {
                    return Ok(());
                }
                panel.update_in(cx, |panel, window, cx| {
                    if let Some(relation) = test_relation {
                        panel.start_reviewed_java_test(scenario, tree, relation, window, cx);
                    } else {
                        panel.start_session(scenario, context, None, Some(tree), window, cx);
                    }
                })?;
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
            return;
        }
        let Some(binary) = curr_session.read(cx).binary().cloned() else {
            return;
        };
        let task_context = curr_session.read(cx).task_context().clone();

        let curr_session_id = curr_session.read(cx).session_id();
        self.sessions_with_children
            .retain(|session, _| session.read(cx).session_id(cx) != curr_session_id);
        let task = dap_store_handle.update(cx, |dap_store, cx| {
            if dap_store.session_by_id(curr_session_id).is_some() {
                dap_store.shutdown_session(curr_session_id, cx)
            } else {
                Task::ready(Ok(()))
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            task.await?;
            if !curr_session.update(cx, |session, cx| session.can_restart(cx)) {
                return Ok(());
            }

            let session = dap_store_handle.update(cx, |dap_store, cx| {
                dap_store.new_session(label, adapter, task_context, None, quirks, cx)
            });
            let task = session.update(cx, |session, cx| {
                session.boot(binary, worktree, dap_store_handle.downgrade(), cx)
            });
            Self::register_session(this.clone(), session.clone(), true, cx).await?;

            if let Err(error) = task.await {
                session
                    .update(cx, |session, cx| {
                        session
                            .console_output(cx)
                            .unbounded_send(format!(
                                "Session failed to restart with error: {}",
                                error
                            ))
                            .ok();
                        session.shutdown(cx)
                    })
                    .await;

                return Err(error);
            };

            Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn handle_start_debugging_request(
        &mut self,
        request: &StartDebuggingRequestArguments,
        parent_session: Entity<Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = parent_session.read(cx).worktree() else {
            log::error!("Attempted to start a child-session from a non-running session");
            return;
        };

        let dap_store_handle = self.project.read(cx).dap_store();
        let label = self.label_for_child_session(&parent_session, request, cx);
        let adapter = parent_session.read(cx).adapter();
        let quirks = parent_session.read(cx).quirks();
        let Some(mut binary) = parent_session.read(cx).binary().cloned() else {
            log::error!("Attempted to start a child-session without a binary");
            return;
        };
        let task_context = parent_session.read(cx).task_context().clone();
        binary.request_args = request.clone();
        cx.spawn_in(window, async move |this, cx| {
            if !parent_session.update(cx, |session, cx| {
                !session.is_terminated() && session.can_restart(cx)
            }) {
                return Ok(());
            }
            let session = dap_store_handle.update(cx, |dap_store, cx| {
                dap_store.new_session(
                    label,
                    adapter,
                    task_context,
                    Some(parent_session.clone()),
                    quirks,
                    cx,
                )
            });
            let task = session.update(cx, |session, cx| {
                session.boot(binary, worktree, dap_store_handle.downgrade(), cx)
            });
            // Focus child sessions if the parent has never emitted a stopped event;
            // this improves our JavaScript experience, as it always spawns a "main" session that then spawns subsessions.
            let parent_ever_stopped = parent_session.update(cx, |this, _| this.has_ever_stopped());
            Self::register_session(this, session, !parent_ever_stopped, cx).await?;
            task.await
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn close_session(
        &mut self,
        entity_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .sessions_with_children
            .keys()
            .find(|other| entity_id == other.entity_id())
            .cloned()
        else {
            return;
        };
        session.update(cx, |this, cx| {
            this.running_state().update(cx, |this, cx| {
                this.serialize_layout(window, cx);
            });
        });
        let session_id = session.update(cx, |this, cx| this.session_id(cx));
        let should_prompt = self
            .project
            .update(cx, |this, cx| {
                let session = this.dap_store().read(cx).session_by_id(session_id);
                session.map(|session| !session.read(cx).is_terminated())
            })
            .unwrap_or_default();

        cx.spawn_in(window, async move |this, cx| {
            if should_prompt {
                let response = cx.prompt(
                    gpui::PromptLevel::Warning,
                    ui::t("This Debug Session is still running. Are you sure you want to terminate it?"),
                    None,
                    &[ui::t("Yes"), ui::t("No")],
                );
                if response.await == Ok(1) {
                    return;
                }
            }
            session.update(cx, |session, cx| session.shutdown(cx));
            this.update(cx, |this, cx| {
                this.retain_sessions(&|other: &Entity<DebugSession>| {
                    entity_id != other.entity_id()
                });
                if let Some(active_session_id) = this
                    .active_session
                    .as_ref()
                    .map(|session| session.entity_id())
                    && active_session_id == entity_id
                {
                    this.active_session = this.sessions_with_children.keys().next().cloned();
                }
                cx.notify()
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(running_state) = self
            .active_session
            .as_ref()
            .map(|session| session.read(cx).running_state().clone())
        {
            let pane_items_status = running_state.read(cx).pane_items_status(cx);
            let this = cx.weak_entity();

            let context_menu = ContextMenu::build(window, cx, |mut menu, _window, _cx| {
                for (item_kind, is_visible) in pane_items_status.into_iter() {
                    menu = menu.toggleable_entry(item_kind, is_visible, IconPosition::End, None, {
                        let this = this.clone();
                        move |window, cx| {
                            this.update(cx, |this, cx| {
                                if let Some(running_state) = this
                                    .active_session
                                    .as_ref()
                                    .map(|session| session.read(cx).running_state().clone())
                                {
                                    running_state.update(cx, |state, cx| {
                                        if is_visible {
                                            state.remove_pane_item(item_kind, window, cx);
                                        } else {
                                            state.add_pane_item(item_kind, position, window, cx);
                                        }
                                    })
                                }
                            })
                            .ok();
                        }
                    });
                }

                menu
            });

            window.focus(&context_menu.focus_handle(cx), cx);
            let subscription = cx.subscribe(&context_menu, |this, _, _: &DismissEvent, cx| {
                this.context_menu.take();
                cx.notify();
            });
            self.context_menu = Some((context_menu, position, subscription));
        }
    }

    fn copy_debug_adapter_arguments(
        &mut self,
        _: &CopyDebugAdapterArguments,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = maybe!({
            let mut session = self.active_session()?.read(cx).session(cx);
            while let Some(parent) = session.read(cx).parent_session().cloned() {
                session = parent;
            }
            let binary = session.read(cx).binary()?;
            let content = serde_json::to_string_pretty(&binary).ok()?;
            Some(content)
        });
        if let Some(content) = content {
            cx.write_to_clipboard(ClipboardItem::new_string(content));
        }
    }

    pub(super) fn java_configuration_workspace(&self, cx: &App) -> Option<WeakEntity<Workspace>> {
        let project = self.project.read(cx);
        (project.is_local()
            && !project.is_shared()
            && project
                .visible_worktrees(cx)
                .any(|tree| project.java_project(tree.read(cx).id()).is_some()))
        .then(|| self.workspace.clone())
    }

    fn configuration_action(&self, cx: &App) -> (&'static str, Box<dyn gpui::Action>) {
        if self.java_configuration_workspace(cx).is_some() {
            (
                ui::t("Edit Configurations…"),
                crate::java::EditApplication.boxed_clone(),
            )
        } else {
            (
                ui::t("Choose Debug Configuration"),
                crate::ChooseDebugConfiguration.boxed_clone(),
            )
        }
    }

    fn open_debugger_help(cx: &mut App) {
        cx.open_url("https://github.com/Refinex-Space/luma/blob/develop/docs/src/debugger.md");
    }

    fn top_controls_strip(
        &mut self,
        size: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (config_label, config_action) = self.configuration_action(cx);
        let mut header = ui::tool_window_header(ui::t("Debugger"), cx)
            .debug_selector(|| "debug-toolbar".into())
            .track_focus(&self.toolbar_focus)
            .on_key_down(cx.listener(Self::toolbar_key_down));
        let state = self.running_state(cx);
        let mut overflow = Vec::new();
        let mut hidden_thread = false;
        let mut hidden_session = false;
        let mut hidden_history = false;
        let mut history_disabled = None;

        // Reserve More and Hide before fitting session controls. The query measures the
        // panel itself, including the header's horizontal padding, in the current frame.
        let gap = rems(0.125) * window.rem_size();
        let stride = ui::DynamicSpacing::Base24.rems(cx) * window.rem_size() + gap;
        let available = size.width - rems(0.875) * window.rem_size();
        let mut slots = ((available / stride).floor() as usize).saturating_sub(2);
        let mut reserve = |count| {
            if slots < count {
                false
            } else {
                slots -= count;
                true
            }
        };
        let show_new;
        if let Some(state) = &state {
            let running = state.read(cx);
            let session = running.session().clone();
            let status = running.thread_status(cx).unwrap_or(ThreadStatus::Exited);
            let terminated = session.read(cx).is_terminated();
            let attached = session.read(cx).is_attached();
            let capabilities = running.capabilities(cx);
            let single_thread = capabilities
                .supports_single_thread_execution_requests
                .unwrap_or_default()
                && status != ThreadStatus::Running;
            let stop_label = if session.read(cx).is_building() {
                ui::t("Stop Debugging")
            } else if capabilities
                .supports_terminate_threads_request
                .unwrap_or_default()
            {
                ui::t("Terminate Thread")
            } else {
                ui::t("Terminate All Threads")
            };
            let stopped_only = if terminated {
                Some(ui::t("Debug session ended"))
            } else {
                match status {
                    ThreadStatus::Stopped => None,
                    ThreadStatus::Running | ThreadStatus::Stepping => {
                        Some(ui::t("Pause the program first"))
                    }
                    _ => Some(ui::t("No paused thread")),
                }
            };
            let threads = session
                .read(cx)
                .is_started()
                .then(|| session.update(cx, |session, cx| session.threads(cx)));
            let has_thread = threads.as_ref().is_some_and(|threads| {
                threads.iter().any(|(thread, _)| {
                    state
                        .read(cx)
                        .thread_id()
                        .is_some_and(|id| id.0 == thread.id)
                })
            });

            let show_stop = reserve(1);
            let show_resume = reserve(1);
            let show_restart = reserve(1);
            let show_steps = reserve(3);
            let show_session = reserve(2);
            let show_thread = has_thread && reserve(2);
            let show_smart_step = show_steps && reserve(1);
            let show_execution_point = show_steps && reserve(1);
            let show_continue_thread = single_thread && reserve(1);
            let show_detach = attached && reserve(1);
            show_new = reserve(1);
            let history = cx.has_flag::<DebuggerHistoryFeatureFlag>();
            let show_history = history && reserve(2);
            hidden_session = !show_session;
            hidden_thread = has_thread && !show_thread;
            hidden_history = history && !show_history;
            history_disabled = if matches!(status, ThreadStatus::Running | ThreadStatus::Stepping) {
                Some(ui::t("Pause the program first"))
            } else if session.read(cx).historic_snapshots().is_empty() {
                Some(ui::t("No history"))
            } else {
                None
            };

            let target = DebugTarget::new(state, cx);
            let mut buttons = Vec::new();
            let mut add = |show: bool, control: DebugControl| {
                if show {
                    buttons.push(control.button(target, &self.focus_handle, window, cx));
                } else {
                    overflow.push(control);
                }
            };
            if status == ThreadStatus::Running {
                add(
                    show_resume,
                    DebugControl {
                        id: "debug-pause",
                        icon: IconName::DebugPause,
                        label: ui::t("Pause Program"),
                        action: &Pause,
                        disabled: terminated.then(|| ui::t("Debug session ended")),
                        invoke: |state, _, cx| state.pause_thread(cx),
                    },
                );
            } else {
                add(
                    show_resume,
                    DebugControl {
                        id: "debug-continue",
                        icon: IconName::DebugContinue,
                        label: ui::t("Continue Program"),
                        action: &Continue,
                        disabled: stopped_only,
                        invoke: |state, _, cx| state.continue_program(cx),
                    },
                );
                if single_thread {
                    add(
                        show_continue_thread,
                        DebugControl {
                            id: "debug-continue-thread",
                            icon: IconName::DebugContinueThread,
                            label: ui::t("Continue Thread"),
                            action: &ContinueThread,
                            disabled: stopped_only,
                            invoke: |state, _, cx| state.continue_thread(cx),
                        },
                    );
                }
            }
            add(
                show_execution_point,
                DebugControl {
                    id: "show-execution-point",
                    icon: IconName::Crosshair,
                    label: ui::t("Show Execution Point"),
                    action: &ShowExecutionPoint,
                    disabled: stopped_only.or_else(|| {
                        session
                            .read(cx)
                            .active_snapshot_index()
                            .map(|_| ui::t("No current execution point"))
                    }),
                    invoke: RunningState::show_execution_point,
                },
            );
            add(
                show_steps,
                DebugControl {
                    id: "step-over",
                    icon: IconName::DebugStepOver,
                    label: ui::t("Step Over"),
                    action: &StepOver,
                    disabled: stopped_only,
                    invoke: |state, _, cx| state.step_over(cx),
                },
            );
            add(
                show_steps,
                DebugControl {
                    id: "step-into",
                    icon: IconName::DebugStepInto,
                    label: ui::t("Step Into"),
                    action: &StepInto,
                    disabled: stopped_only,
                    invoke: RunningState::step_into,
                },
            );
            add(
                show_smart_step,
                DebugControl {
                    id: "smart-step-into",
                    icon: IconName::DebugSmartStepInto,
                    label: ui::t("Smart Step Into"),
                    action: &SmartStepInto,
                    disabled: stopped_only.or_else(|| {
                        (capabilities.supports_step_in_targets_request != Some(true))
                            .then(|| ui::t("This debugger does not support Smart Step Into"))
                    }),
                    invoke: RunningState::smart_step_into,
                },
            );
            add(
                show_steps,
                DebugControl {
                    id: "step-out",
                    icon: IconName::DebugStepOut,
                    label: ui::t("Step Out"),
                    action: &StepOut,
                    disabled: stopped_only,
                    invoke: |state, _, cx| state.step_out(cx),
                },
            );
            add(
                show_restart,
                DebugControl {
                    id: "debug-restart",
                    icon: IconName::RotateCcw,
                    label: ui::t("Rerun Session"),
                    action: &RerunSession,
                    disabled: None,
                    invoke: RunningState::rerun_session,
                },
            );
            add(
                show_stop,
                DebugControl {
                    id: "debug-stop",
                    icon: IconName::Stop,
                    label: stop_label,
                    action: &Stop,
                    disabled: terminated.then(|| ui::t("Debug session ended")),
                    invoke: |state, _, cx| {
                        if state.session().read(cx).is_building() {
                            state
                                .session()
                                .update(cx, |session, cx| session.shutdown(cx).detach());
                        } else {
                            state.stop_thread(cx);
                        }
                    },
                },
            );
            if attached {
                add(
                    show_detach,
                    DebugControl {
                        id: "debug-disconnect",
                        icon: IconName::DebugDetach,
                        label: ui::t("Detach"),
                        action: &Detach,
                        disabled: if status == ThreadStatus::Running {
                            None
                        } else {
                            stopped_only
                        },
                        invoke: |state, _, cx| state.detach_client(cx),
                    },
                );
            }

            header = header.children(buttons);
            if show_history {
                header = header.child(
                    SplitButton::new(
                        self.render_history_button(target, history_disabled, cx),
                        self.render_history_toggle_button(history_disabled, state, cx)
                            .into_any_element(),
                    )
                    .style(ui::SplitButtonStyle::Outlined),
                );
            }
            let extra = stride * slots as f32;
            let thread_extra = if show_thread {
                (extra * 0.35).min(rems(8.) * window.rem_size())
            } else {
                px(0.)
            };
            let compact = stride * 2. - gap;
            let session_width = show_session
                .then_some((compact + extra - thread_extra).min(rems(16.) * window.rem_size()));
            let thread_width = show_thread.then_some(compact + thread_extra);
            header = header
                .child(div().flex_1().min_w_0())
                .children(threads.and_then(|threads| {
                    self.render_thread_dropdown(state, threads, thread_width, window, cx)
                }))
                .children(self.render_session_menu_with_width(
                    self.active_session(),
                    Some(state.clone()),
                    session_width,
                    window,
                    cx,
                ));
        } else {
            header = header.child(
                div().flex_1().min_w_0().overflow_hidden().child(
                    Label::new(ui::t("Debugger"))
                        .truncate()
                        .weight(gpui::FontWeight::MEDIUM),
                ),
            );
            show_new = reserve(1);
        }
        if show_new {
            let label = ui::t("Start Debug Session");
            header = header.child(
                IconButton::toolbar("debug-new-session", IconName::Plus, label)
                    .when_some(
                        ui::KeyBinding::for_action_in(&crate::Start, &self.focus_handle, cx)
                            .keyboard_shortcut_text(window, cx),
                        |button, shortcut| button.aria_keyshortcuts(shortcut),
                    )
                    .tooltip(Tooltip::for_action_title_in(
                        label,
                        &crate::Start,
                        &self.focus_handle,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(crate::Start.boxed_clone(), cx)
                    }),
            );
        }
        let panel = cx.weak_entity();
        let focus = self.focus_handle.clone();
        let menu = PopoverMenu::new("debug-overflow")
            .anchor(Anchor::TopRight)
            .trigger(IconButton::toolbar(
                "debug-more-actions",
                IconName::Ellipsis,
                ui::t("More actions"),
            ))
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |menu, _, cx| {
                    let mut menu = menu.context(focus.clone());
                    if let Some(state) = &state {
                        let target = DebugTarget::new(state, cx);
                        for control in &overflow {
                            menu = menu.item(control.entry(panel.clone(), target));
                        }
                        if hidden_thread {
                            menu = menu.action_with_icon(
                                ui::t("Select a Debug Thread"),
                                IconName::ListTree,
                                ToggleThreadPicker.boxed_clone(),
                            );
                        }
                        if hidden_session {
                            menu = menu.action_with_icon(
                                ui::t("Select a Debug Session"),
                                IconName::Debug,
                                ToggleSessionPicker.boxed_clone(),
                            );
                        }
                        if hidden_history {
                            let history_panel = panel.clone();
                            menu = menu.item(
                                ui::ContextMenuEntry::new(ui::t("Step Back in Session History"))
                                    .icon(IconName::HistoryRerun)
                                    .when_some(history_disabled, |entry, reason| {
                                        entry.disabled_with_reason(reason)
                                    })
                                    .handler({
                                        let panel = history_panel.clone();
                                        move |_, cx| {
                                            if let Some(state) = target.current(&panel, cx) {
                                                state.update(cx, Self::back_in_history);
                                            }
                                        }
                                    }),
                            );
                            if let Some(reason) = history_disabled {
                                menu = menu.item(
                                    ui::ContextMenuEntry::new(ui::t("Show Session History"))
                                        .disabled_with_reason(reason),
                                );
                            } else {
                                menu = menu.submenu(
                                    ui::t("Show Session History"),
                                    move |menu, _, cx| {
                                        Self::history_menu(menu, history_panel.clone(), target, cx)
                                    },
                                );
                            }
                        }
                    }
                    menu.when(!show_new, |menu| {
                        menu.action_with_icon(
                            ui::t("Start Debug Session"),
                            IconName::Plus,
                            crate::Start.boxed_clone(),
                        )
                    })
                    .when(
                        !overflow.is_empty()
                            || hidden_thread
                            || hidden_session
                            || hidden_history
                            || !show_new,
                        |menu| menu.separator(),
                    )
                    .action_with_icon(
                        config_label,
                        IconName::Settings,
                        config_action.boxed_clone(),
                    )
                    .action_with_icon(
                        ui::t("Open Debug Adapter Logs"),
                        IconName::Notepad,
                        debugger_tools::OpenDebugAdapterLogs.boxed_clone(),
                    )
                    .item(
                        ui::ContextMenuEntry::new(ui::t("Open Documentation"))
                            .icon(IconName::CircleHelp)
                            .handler(|_, cx| Self::open_debugger_help(cx)),
                    )
                }))
            });
        let panel = cx.weak_entity();
        header.child(menu).child(
            IconButton::toolbar(
                "debug-hide-panel",
                IconName::Dash,
                ui::t("Hide Tool Window"),
            )
            .on_click(move |_, window, cx| {
                let Some(panel) = panel.upgrade() else { return };
                let focused = panel.focus_handle(cx).contains_focused(window, cx);
                let workspace = panel.read(cx).workspace.clone();
                panel.update(cx, |_, cx| cx.emit(PanelEvent::Close));
                if focused {
                    workspace
                        .update(cx, |workspace, cx| workspace.focus_center_pane(window, cx))
                        .log_err();
                }
            }),
        )
    }

    fn toolbar_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let previous = window.focused(cx);
        match event.keystroke.key.as_str() {
            "left" => window.focus_prev(cx),
            "right" => window.focus_next(cx),
            "escape" => {
                self.focus_handle.focus(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        }
        if !self.toolbar_focus.contains_focused(window, cx)
            && let Some(previous) = previous
        {
            previous.focus(window, cx);
        }
        cx.stop_propagation();
    }

    pub(crate) fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.active_session() {
            session.update(cx, |session, cx| {
                session.running_state().update(cx, |running, cx| {
                    running.activate_pane_in_direction(direction, window, cx);
                })
            });
        }
    }

    pub(crate) fn activate_item(
        &mut self,
        item: DebuggerPaneItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.active_session() {
            session.update(cx, |session, cx| {
                session.running_state().update(cx, |running, cx| {
                    running.activate_item(item, window, cx);
                });
            });
        } else if item == DebuggerPaneItem::BreakpointList {
            self.breakpoint_list.focus_handle(cx).focus(window, cx);
        }
    }

    pub(crate) fn activate_session_by_id(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self
            .sessions_with_children
            .keys()
            .find(|session| session.read(cx).session_id(cx) == session_id)
        {
            self.activate_session(session.clone(), window, cx);
        }
    }

    pub(crate) fn activate_session(
        &mut self,
        session_item: Entity<DebugSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        debug_assert!(self.sessions_with_children.contains_key(&session_item));
        if let Some(previous) = &self.active_session
            && previous != &session_item
        {
            previous
                .read(cx)
                .running_state()
                .clone()
                .update(cx, |running, cx| running.cancel_step_into(window, cx));
        }
        session_item.focus_handle(cx).focus(window, cx);
        session_item.update(cx, |this, cx| {
            this.running_state().update(cx, |this, cx| {
                this.go_to_selected_stack_frame(window, cx);
            });
        });
        self.active_session = Some(session_item);
        cx.notify();
    }

    pub(super) fn worktree_debug_path(directory: &RelPath) -> Option<RelPathBuf> {
        if !paths::is_local_settings_directory(directory) {
            return None;
        }
        Some(
            directory
                .parent()?
                .join(paths::local_debug_file_relative_path()),
        )
    }

    pub(crate) fn go_to_scenario_definition(
        &self,
        kind: TaskSourceKind,
        scenario: DebugScenario,
        worktree_id: WorktreeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Ok(()));
        };
        if project::debugger::java::is_application(&scenario)
            && matches!(&kind, TaskSourceKind::Worktree { id, directory_in_worktree, .. }
                if *id == worktree_id && directory_in_worktree.as_unix_str() == paths::local_settings_folder_name())
        {
            workspace.update(cx, |workspace, cx| {
                crate::java::edit_application(
                    workspace,
                    Some((worktree_id, crate::java::ApplicationSource::Saved(scenario))),
                    window,
                    cx,
                );
            });
            return Task::ready(Ok(()));
        }
        let project_path = match kind {
            TaskSourceKind::AbsPath { abs_path, .. } => {
                let Some(project_path) = workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .project_path_for_absolute_path(&abs_path, cx)
                else {
                    return Task::ready(Err(anyhow!("no abs path")));
                };

                project_path
            }
            TaskSourceKind::Worktree {
                id,
                directory_in_worktree: dir,
                ..
            } => {
                let Some(relative_path) =
                    Self::worktree_debug_path(&dir).filter(|_| id == worktree_id)
                else {
                    return Task::ready(Err(anyhow!(ui::t(
                        "Task configuration or workspace access changed"
                    ))));
                };
                ProjectPath {
                    worktree_id: id,
                    path: relative_path.into(),
                }
            }
            _ => return self.save_scenario(scenario, worktree_id, window, cx),
        };

        let editor = workspace.update(cx, |workspace, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        });
        cx.spawn_in(window, async move |_, cx| {
            let editor = editor.await?;
            let editor = cx
                .update(|_, cx| editor.act_as::<Editor>(cx))?
                .context("expected editor")?;

            // unfortunately debug tasks don't have an easy way to globally
            // identify them. to jump to the one that you just created or an
            // old one that you're choosing to edit we use a heuristic of searching for a line with `label:  <your label>` from the end rather than the start so we bias towards more renctly
            editor.update_in(cx, |editor, window, cx| {
                let row = editor.text(cx).lines().enumerate().find_map(|(row, text)| {
                    if text.contains(scenario.label.as_ref()) && text.contains("\"label\": ") {
                        Some(row)
                    } else {
                        None
                    }
                });
                if let Some(row) = row {
                    editor.go_to_singleton_buffer_point(
                        text::Point::new(row as u32, 4),
                        window,
                        cx,
                    );
                }
            })?;

            Ok(())
        })
    }

    pub(crate) fn save_scenario(
        &self,
        scenario: DebugScenario,
        worktree_id: WorktreeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let this = cx.weak_entity();
        let project = self.project.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                let Some(mut path) = workspace.absolute_path_of_worktree(worktree_id, cx) else {
                    return Task::ready(Err(anyhow!("Couldn't get worktree path")));
                };

                let java = scenario.adapter.as_ref() == dap::JAVA_JDT;
                let serialized_scenario = serde_json::to_value(scenario);

                cx.spawn_in(window, async move |workspace, cx| {
                    let serialized_scenario = serialized_scenario?;
                    let fs =
                        workspace.read_with(cx, |workspace, _| workspace.app_state().fs.clone())?;

                    if java {
                        let root = path.clone();
                        for target in [
                            root.join(paths::local_settings_folder_name()),
                            root.join(paths::local_debug_file_relative_path().as_std_path()),
                        ] {
                            if let Some(info) = fs.metadata(&target).await? {
                                anyhow::ensure!(
                                    !info.is_symlink
                                        && !info.is_fifo
                                        && info.is_writable
                                        && fs
                                            .canonicalize(&target)
                                            .await?
                                            .starts_with(fs.canonicalize(&root).await?),
                                    "Unsafe Java configuration path"
                                );
                                #[cfg(unix)]
                                if !fs.is_fake() && !info.is_dir {
                                    use std::os::unix::fs::MetadataExt as _;
                                    let metadata = cx
                                        .background_spawn(async move { target.symlink_metadata() })
                                        .await?;
                                    anyhow::ensure!(
                                        metadata.is_file() && metadata.nlink() == 1,
                                        "Linked Java configuration"
                                    );
                                }
                            }
                        }
                        project.update(cx, |project, cx| {
                            project.check_java_run_access(worktree_id, cx)
                        })?;
                    }
                    path.push(paths::local_settings_folder_name());
                    if !fs.is_dir(path.as_path()).await {
                        fs.create_dir(path.as_path()).await?;
                    }
                    path.pop();

                    path.push(paths::local_debug_file_relative_path().as_std_path());
                    let path = path.as_path();

                    if !fs.is_file(path).await {
                        fs.create_file(path, Default::default()).await?;
                        fs.write(
                            path,
                            settings::initial_local_debug_tasks_content()
                                .to_string()
                                .as_bytes(),
                        )
                        .await?;
                    }
                    let project_path = workspace.update(cx, |workspace, cx| {
                        workspace
                            .project()
                            .read(cx)
                            .project_path_for_absolute_path(path, cx)
                            .context(
                                "Couldn't get project path for .zed/debug.json in active worktree",
                            )
                    })??;

                    let editor = this
                        .update_in(cx, |this, window, cx| {
                            this.workspace.update(cx, |workspace, cx| {
                                workspace.open_path(project_path, None, true, window, cx)
                            })
                        })??
                        .await?;
                    let editor = cx
                        .update(|_, cx| editor.act_as::<Editor>(cx))?
                        .context("expected editor")?;

                    let new_scenario = serde_json_lenient::to_string_pretty(&serialized_scenario)?
                        .lines()
                        .map(|l| format!("  {l}"))
                        .join("\n");

                    if java {
                        project.update(cx, |project, cx| {
                            project.check_java_run_access(worktree_id, cx)
                        })?;
                        anyhow::ensure!(
                            project.read_with(cx, |project, cx| project
                                .project_path_for_absolute_path(path, cx)
                                .is_some_and(|location| location.worktree_id == worktree_id)),
                            "Java worktree changed"
                        );
                    }
                    editor
                        .update_in(cx, |editor, window, cx| {
                            Self::insert_task_into_editor(editor, new_scenario, project, window, cx)
                        })??
                        .await
                })
            })
            .unwrap_or_else(|err| Task::ready(Err(err)))
    }

    pub fn insert_task_into_editor(
        editor: &mut Editor,
        new_scenario: String,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Result<Task<Result<()>>> {
        tasks_ui::insert_task_json_into_editor(editor, new_scenario, window, cx)?;
        Ok(editor.save(SaveOptions::default(), project, window, cx))
    }

    pub(crate) fn toggle_thread_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thread_picker_menu_handle.toggle(window, cx);
    }

    pub(crate) fn toggle_session_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session_picker_menu_handle.toggle(window, cx);
    }

    fn toggle_zoom(
        &mut self,
        _: &workspace::ToggleZoom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_zoomed {
            cx.emit(PanelEvent::ZoomOut);
        } else {
            if !self.focus_handle(cx).contains_focused(window, cx) {
                cx.focus_self(window);
            }
            cx.emit(PanelEvent::ZoomIn);
        }
    }

    fn label_for_child_session(
        &self,
        parent_session: &Entity<Session>,
        request: &StartDebuggingRequestArguments,
        cx: &mut Context<'_, Self>,
    ) -> Option<SharedString> {
        let adapter = parent_session.read(cx).adapter();
        if let Some(adapter) = DapRegistry::global(cx).adapter(&adapter)
            && let Some(label) = adapter.label_for_child_session(request)
        {
            return Some(label.into());
        }
        None
    }

    fn retain_sessions(&mut self, keep: &dyn Fn(&Entity<DebugSession>) -> bool) {
        self.sessions_with_children
            .retain(|session, _| keep(session));
        for children in self.sessions_with_children.values_mut() {
            children.retain(|child| {
                let Some(child) = child.upgrade() else {
                    return false;
                };
                keep(&child)
            });
        }
    }

    fn back_in_history(state: &mut RunningState, cx: &mut Context<RunningState>) {
        if matches!(
            state.thread_status(cx),
            Some(ThreadStatus::Running | ThreadStatus::Stepping)
        ) {
            return;
        }
        state.session().update(cx, |session, cx| {
            let index = session
                .active_snapshot_index()
                .unwrap_or_else(|| session.historic_snapshots().len());
            if let Some(previous) = index.checked_sub(1) {
                session.select_historic_snapshot(Some(previous), cx);
            }
        });
    }

    fn render_history_button(
        &self,
        target: DebugTarget,
        disabled: Option<&'static str>,
        cx: &Context<Self>,
    ) -> ButtonLike {
        let panel = cx.weak_entity();
        let label = ui::t("Step Back in Session History");
        let extent = ui::DynamicSpacing::Base24.rems(cx);
        ButtonLike::new_rounded_left(target.button_id("debug-back-in-history"))
            .layer(ElevationIndex::ModalSurface)
            .width(extent)
            .height(extent.into())
            .tab_index(0_isize)
            .aria_label(label)
            .child(
                Icon::new(IconName::HistoryRerun)
                    .size(IconSize::Medium)
                    .when(disabled.is_some(), |icon| icon.color(Color::Disabled)),
            )
            .tooltip(Tooltip::text(label))
            .when_some(disabled, |button, reason| {
                button
                    .disabled(true)
                    .aria_description(reason)
                    .tooltip(move |_, cx| Tooltip::with_meta(label, None, reason, cx))
            })
            .on_click(move |_, _, cx| {
                if let Some(state) = target.current(&panel, cx) {
                    state.update(cx, Self::back_in_history);
                }
            })
    }

    fn render_history_toggle_button(
        &self,
        disabled: Option<&'static str>,
        running_state: &Entity<RunningState>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let extent = ui::DynamicSpacing::Base24.rems(cx);
        let label = ui::t("Show Session History");
        let target = DebugTarget::new(running_state, cx);
        let panel = cx.weak_entity();
        PopoverMenu::new("debug-back-in-history-menu")
            .trigger(
                ButtonLike::new_rounded_right(
                    target.button_id("debug-back-in-history-menu-trigger"),
                )
                .layer(ElevationIndex::ModalSurface)
                .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                .tab_index(0_isize)
                .aria_label(label)
                .tooltip(Tooltip::text(label))
                .when_some(disabled, |button, reason| {
                    button
                        .disabled(true)
                        .aria_description(reason)
                        .tooltip(move |_, cx| Tooltip::with_meta(label, None, reason, cx))
                })
                .width(extent)
                .height(extent.into())
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .when(disabled.is_some(), |icon| icon.color(Color::Disabled)),
                ),
            )
            .menu({
                move |window, cx| {
                    Some(ContextMenu::build(window, cx, |menu, _, cx| {
                        Self::history_menu(menu, panel.clone(), target, cx)
                    }))
                }
            })
            .anchor(Anchor::TopRight)
    }

    fn history_menu(
        mut menu: ContextMenu,
        panel: WeakEntity<Self>,
        target: DebugTarget,
        cx: &App,
    ) -> ContextMenu {
        let Some(state) = target.current(&panel, cx) else {
            return menu;
        };
        let select = |index: Option<usize>| {
            let panel = panel.clone();
            move |_: &mut Window, cx: &mut App| {
                let Some(state) = target.current(&panel, cx) else {
                    return;
                };
                if matches!(
                    state.read(cx).thread_status(cx),
                    Some(ThreadStatus::Running | ThreadStatus::Stepping)
                ) {
                    return;
                }
                state.update(cx, |state, cx| {
                    state.session().update(cx, |session, cx| {
                        session.select_historic_snapshot(index, cx);
                    });
                });
            }
        };
        let history = state.read(cx).session().read(cx).historic_snapshots();
        menu = menu.entry(ui::t("Current State"), None, select(None));
        if !history.is_empty() {
            menu = menu.separator();
        }
        for index in (0..history.len()).rev() {
            menu = menu.entry(format!("history-{}", index + 1), None, select(Some(index)));
        }
        menu
    }
}

async fn register_session_inner(
    this: &WeakEntity<DebugPanel>,
    session: Entity<Session>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<DebugSession>> {
    let adapter_name = session.read_with(cx, |session, _| session.adapter());
    this.update_in(cx, |_, window, cx| {
        cx.subscribe_in(
            &session,
            window,
            move |this, session, event: &SessionStateEvent, window, cx| match event {
                SessionStateEvent::Shutdown(reason) => {
                    let failed = *reason == SessionEndReason::AdapterTerminated
                        && session
                            .read(cx)
                            .process_exit_code()
                            .is_some_and(|code| code != 0);
                    if failed
                        && !this.has_live_session(cx)
                        && this
                            .active_session
                            .as_ref()
                            .is_some_and(|active| active.read(cx).session(cx) == *session)
                    {
                        // Leave the failure visible without reopening a hidden dock or
                        // moving focus away from the editor.
                        this.layout.take();
                    } else {
                        this.restore_debug_layout(window, cx);
                    }
                }
                SessionStateEvent::Restart => {
                    this.handle_restart_request(session.clone(), window, cx);
                }
                SessionStateEvent::SpawnChildSession { request } => {
                    this.handle_start_debugging_request(request, session.clone(), window, cx);
                }
                _ => {}
            },
        )
        .detach();
    })
    .ok();
    let serialized_layout = this
        .update(cx, |_, cx| {
            persistence::get_serialized_layout(&adapter_name, &db::kvp::KeyValueStore::global(cx))
        })
        .ok()
        .flatten();
    let debug_session = this.update_in(cx, |this, window, cx| {
        let parent_session = this
            .sessions_with_children
            .keys()
            .find(|p| Some(p.read(cx).session_id(cx)) == session.read(cx).parent_id(cx))
            .cloned();
        this.retain_sessions(&|session: &Entity<DebugSession>| {
            !session
                .read(cx)
                .running_state()
                .read(cx)
                .session()
                .read(cx)
                .is_terminated()
        });

        let debug_session = DebugSession::running(
            this.project.clone(),
            this.workspace.clone(),
            parent_session
                .as_ref()
                .map(|p| p.read(cx).running_state().read(cx).debug_terminal.clone()),
            session,
            serialized_layout,
            this.position(window, cx).axis(),
            window,
            cx,
        );

        // We might want to make this an event subscription and only notify when a new thread is selected
        // This is used to filter the command menu correctly
        cx.observe(
            &debug_session.read(cx).running_state().clone(),
            |_, _, cx| cx.notify(),
        )
        .detach();
        let insert_position = this
            .sessions_with_children
            .keys()
            .position(|session| Some(session) == parent_session.as_ref())
            .map(|position| position + 1)
            .unwrap_or(this.sessions_with_children.len());
        // Maintain topological sort order of sessions
        let (_, old) = this.sessions_with_children.insert_before(
            insert_position,
            debug_session.clone(),
            Default::default(),
        );
        debug_assert!(old.is_none());
        if let Some(parent_session) = parent_session {
            this.sessions_with_children
                .entry(parent_session)
                .and_modify(|children| children.push(debug_session.downgrade()));
        }

        debug_session
    })?;
    Ok(debug_session)
}

impl EventEmitter<PanelEvent> for DebugPanel {}

impl Focusable for DebugPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for DebugPanel {
    fn persistent_name() -> &'static str {
        "DebugPanel"
    }

    fn panel_key() -> &'static str {
        DEBUG_PANEL_KEY
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        DebuggerSettings::get_global(cx).dock.into()
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if position.axis() != self.position(window, cx).axis() {
            self.sessions_with_children.keys().for_each(|session_item| {
                session_item.update(cx, |item, cx| {
                    item.running_state()
                        .update(cx, |state, _| state.invert_axies())
                })
            });
        }

        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.debugger.get_or_insert_default().dock = Some(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = DebuggerSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn remote_id() -> Option<proto::PanelId> {
        Some(proto::PanelId::DebugPanel)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        DebuggerSettings::get_global(cx)
            .button
            .then_some(IconName::Debug)
    }

    fn icon_tooltip(&self, _window: &Window, cx: &App) -> Option<&'static str> {
        if DebuggerSettings::get_global(cx).button {
            Some(ui::t("Debug Panel"))
        } else {
            None
        }
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn pane(&self) -> Option<Entity<Pane>> {
        None
    }

    fn activation_priority(&self) -> u32 {
        7
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.debugger.get_or_insert_default().button = Some(false);
        }))
    }

    fn set_active(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) {}

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.is_zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if self.is_zoomed != zoomed {
            self.layout = None;
        }
        self.is_zoomed = zoomed;
        cx.notify();
    }
}

impl Render for DebugPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();

        if self
            .active_session
            .as_ref()
            .map(|session| session.read(cx).running_state())
            .map(|state| state.read(cx).has_open_context_menu(cx))
            .unwrap_or(false)
        {
            self.context_menu.take();
        }

        v_flex()
            .size_full()
            .key_context("DebugPanel")
            .child(
                gpui::container_query(cx.processor(Self::top_controls_strip))
                    .h(Tab::container_height(cx))
                    .flex_none(),
            )
            .track_focus(&self.focus_handle(cx))
            .on_action({
                let this = this.clone();
                move |_: &workspace::ActivatePaneLeft, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_pane_in_direction(SplitDirection::Left, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &workspace::ActivatePaneRight, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_pane_in_direction(SplitDirection::Right, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &workspace::ActivatePaneUp, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_pane_in_direction(SplitDirection::Up, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &workspace::ActivatePaneDown, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_pane_in_direction(SplitDirection::Down, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusConsole, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::Console, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusVariables, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::Variables, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusFrames, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::Frames, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusModules, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::Modules, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusLoadedSources, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::LoadedSources, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &FocusTerminal, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::Terminal, window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &ToggleThreadPicker, window, cx| {
                    this.update(cx, |this, cx| {
                        this.toggle_thread_picker(window, cx);
                    })
                    .ok();
                }
            })
            .on_action({
                move |_: &ToggleSessionPicker, window, cx| {
                    this.update(cx, |this, cx| {
                        this.toggle_session_picker(window, cx);
                    })
                    .ok();
                }
            })
            .on_action(cx.listener(Self::toggle_zoom))
            .on_action(cx.listener(|panel, _: &ToggleExpandItem, _, cx| {
                let Some(session) = panel.active_session() else {
                    return;
                };
                let active_pane = session
                    .read(cx)
                    .running_state()
                    .read(cx)
                    .active_pane()
                    .clone();
                active_pane.update(cx, |pane, cx| {
                    let is_zoomed = pane.is_zoomed();
                    pane.set_zoomed(!is_zoomed, cx);
                });
                cx.notify();
            }))
            .on_action(cx.listener(Self::copy_debug_adapter_arguments))
            .when(self.active_session.is_some(), |this| {
                this.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        if this
                            .active_session
                            .as_ref()
                            .map(|session| {
                                let state = session.read(cx).running_state();
                                state.read(cx).has_pane_at_position(event.position)
                            })
                            .unwrap_or(false)
                        {
                            this.deploy_context_menu(event.position, window, cx);
                        }
                    }),
                )
                .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                    deferred(
                        anchored()
                            .position(*position)
                            .anchor(gpui::Anchor::TopLeft)
                            .child(menu.clone()),
                    )
                    .with_priority(1)
                }))
            })
            .map(|this| {
                if let Some(active_session) = self.active_session.clone() {
                    this.child(active_session)
                } else {
                    let docked_to_bottom = self.position(window, cx) == DockPosition::Bottom;

                    let (config_label, config_action) = self.configuration_action(cx);
                    let welcome_experience = v_flex()
                        .when_else(
                            docked_to_bottom,
                            |this| this.w_2_3().h_full().pr_8(),
                            |this| this.w_full().h_1_3(),
                        )
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            Button::new("spawn-new-session-empty-state", ui::t("New Session"))
                                .start_icon(
                                    Icon::new(IconName::Plus)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(crate::Start.boxed_clone(), cx);
                                }),
                        )
                        .child(
                            Button::new("edit-debug-settings", config_label)
                                .start_icon(
                                    Icon::new(IconName::Settings)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(move |_, window, cx| {
                                    window.dispatch_action(config_action.boxed_clone(), cx);
                                }),
                        )
                        .child(
                            Button::new("open-debugger-docs", ui::t("Debugger Docs"))
                                .start_icon(
                                    Icon::new(IconName::Book)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(|_, _, cx| Self::open_debugger_help(cx)),
                        )
                        .child(
                            Button::new(
                                "spawn-new-session-install-extensions",
                                ui::t("Debugger Extensions"),
                            )
                            .start_icon(
                                Icon::new(IconName::Blocks)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    zed_actions::Extensions {
                                        category_filter: Some(
                                            zed_actions::ExtensionCategoryFilter::DebugAdapters,
                                        ),
                                        id: None,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            }),
                        );

                    let has_breakpoints = self
                        .project
                        .read(cx)
                        .breakpoint_store()
                        .read(cx)
                        .all_source_breakpoints(cx)
                        .values()
                        .any(|breakpoints| !breakpoints.is_empty());

                    let breakpoint_list = v_flex()
                        .group("base-breakpoint-list")
                        .when_else(
                            docked_to_bottom,
                            |this| this.min_w_1_3().h_full(),
                            |this| this.size_full().h_2_3(),
                        )
                        .child(
                            h_flex()
                                .track_focus(&self.breakpoint_list.focus_handle(cx))
                                .h(Tab::container_height(cx))
                                .p_1p5()
                                .w_full()
                                .justify_between()
                                .border_b_1()
                                .border_color(cx.theme().colors().border_variant)
                                .child(Label::new(ui::t("Breakpoints")).size(LabelSize::Small))
                                .child(
                                    h_flex().visible_on_hover("base-breakpoint-list").child(
                                        self.breakpoint_list.read(cx).render_control_strip(),
                                    ),
                                ),
                        )
                        .when(has_breakpoints, |this| {
                            this.child(self.breakpoint_list.clone())
                        })
                        .when(!has_breakpoints, |this| {
                            this.child(
                                v_flex().size_full().items_center().justify_center().child(
                                    Label::new(ui::t("No Breakpoints Set"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        });

                    this.child(
                        v_flex()
                            .size_full()
                            .overflow_hidden()
                            .gap_1()
                            .items_center()
                            .justify_center()
                            .map(|this| {
                                if docked_to_bottom {
                                    this.child(
                                        h_flex()
                                            .size_full()
                                            .child(breakpoint_list)
                                            .child(Divider::vertical().h_full())
                                            .child(welcome_experience)
                                            .child(Divider::vertical().h_full()),
                                    )
                                } else {
                                    this.child(
                                        v_flex()
                                            .size_full()
                                            .child(welcome_experience)
                                            .child(Divider::horizontal())
                                            .child(breakpoint_list),
                                    )
                                }
                            }),
                    )
                }
            })
            .into_any()
    }
}

struct DebuggerProvider(Entity<DebugPanel>, Entity<crate::run_toolbar::RunToolbar>);

impl workspace::DebuggerProvider for DebuggerProvider {
    fn run_toolbar(&self) -> Option<gpui::AnyView> {
        Some(self.1.clone().into())
    }

    fn start_session(
        &self,
        definition: DebugScenario,
        context: SharedTaskContext,
        buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.update(cx, |_, cx| {
            cx.defer_in(window, move |this, window, cx| {
                this.start_session(definition, context, buffer, worktree_id, window, cx);
            })
        })
    }

    fn spawn_task_or_modal(
        &self,
        workspace: &mut Workspace,
        action: &tasks_ui::Spawn,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        spawn_task_or_modal(workspace, action, window, cx);
    }

    fn debug_scenario_scheduled(&self, cx: &mut App) {
        self.0.update(cx, |this, _| {
            this.debug_scenario_scheduled_last = true;
        });
    }

    fn task_scheduled(&self, cx: &mut App) {
        self.0.update(cx, |this, _| {
            this.debug_scenario_scheduled_last = false;
        })
    }

    fn debug_scenario_scheduled_last(&self, cx: &App) -> bool {
        self.0.read(cx).debug_scenario_scheduled_last
    }

    fn has_live_session(&self, cx: &App) -> bool {
        self.0.read(cx).active_session().is_some_and(|active| {
            let session = active.read(cx).session(cx).read(cx);
            !session.is_building() && !session.is_terminated() && !session.process_exited()
        })
    }

    fn active_thread_state(&self, cx: &App) -> Option<ThreadStatus> {
        let session = self.0.read(cx).active_session()?;
        let thread = session.read(cx).running_state().read(cx).thread_id()?;
        let session = session.read(cx).session(cx).read(cx);
        if session.is_terminated() || session.process_exited() {
            return None;
        }
        // Some adapters enumerate threads before sending any stopped/continued
        // event. Only a completed launch can imply Running in that interval.
        session
            .thread_state(thread)
            .or_else(|| session.is_started().then_some(ThreadStatus::Running))
    }
}
