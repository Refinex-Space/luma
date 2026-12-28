use crate::persistence::DebuggerPaneItem;
use crate::session::DebugSession;
use crate::session::running::RunningState;
use crate::session::running::breakpoint_list::BreakpointList;

use crate::{
    ClearAllBreakpoints, Continue, ContinueThread, CopyDebugAdapterArguments, Detach,
    FocusBreakpointList, FocusConsole, FocusFrames, FocusLoadedSources, FocusModules,
    FocusTerminal, FocusVariables, NewProcessModal, NewProcessMode, Pause, RerunSession, StepInto,
    StepOut, StepOver, Stop, ToggleExpandItem, ToggleSessionPicker, ToggleThreadPicker,
    persistence, spawn_task_or_modal,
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
use project::debugger::session::{Session, SessionQuirks, SessionState, SessionStateEvent};
use project::{DebugScenarioContext, Fs, ProjectPath, TaskSourceKind, WorktreeId};
use project::{Project, debugger::session::ThreadStatus};
use rpc::proto::{self};
use settings::Settings;
use std::sync::Arc;
use task::{DebugScenario, SharedTaskContext};

use ui::{
    ButtonLike, ContextMenu, Divider, ElevationIndex, PopoverMenu, PopoverMenuHandle, SplitButton,
    Tab, TintColor, Tooltip, prelude::*,
};
use util::redact::redact_command;
use util::rel_path::RelPath;
use util::{ResultExt, debug_panic, maybe};
use workspace::SplitDirection;
use workspace::item::SaveOptions;
use workspace::{
    Item, Pane, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};
use zed_actions::debug_panel::ToggleFocus;

pub struct DebuggerHistoryFeatureFlag;

impl FeatureFlag for DebuggerHistoryFeatureFlag {
    const NAME: &'static str = "debugger-history";
    type Value = PresenceFlag;
}
register_feature_flag!(DebuggerHistoryFeatureFlag);

const DEBUG_PANEL_KEY: &str = "DebugPanel";

struct DebugLayout {
    position: DockPosition,
    visible: bool,
    panel: Option<String>,
    focus: Option<gpui::WeakFocusHandle>,
    _watch: Subscription,
}

pub struct DebugPanel {
    layout: Option<DebugLayout>,
    active_session: Option<Entity<DebugSession>>,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    debug_scenario_scheduled_last: bool,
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
        if scenario.adapter.as_ref() == dap::JAVA_JDT {
            let tree = worktree_id
                .or_else(|| {
                    active_buffer
                        .as_ref()?
                        .read(cx)
                        .file()
                        .map(|file| file.worktree_id(cx))
                })
                .or_else(|| {
                    let mut trees = self.project.read(cx).visible_worktrees(cx);
                    let tree = trees.next()?.read(cx).id();
                    trees.next().is_none().then_some(tree)
                });
            let validated =
                project::debugger::java::validate_scenario(&scenario).and_then(|port| {
                    let tree = tree.context("Choose a Java worktree before starting a session")?;
                    let project = self.project.read(cx);
                    anyhow::ensure!(
                        project.is_local()
                            && !project.is_shared()
                            && project.worktree_for_id(tree, cx).is_some(),
                        "Java debugging requires an unshared local worktree"
                    );
                    Ok((tree, port))
                });
            let (tree, port) = match validated {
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
                                panel.start_approved_session(
                                    scenario,
                                    task_context,
                                    active_buffer,
                                    Some(tree),
                                    window,
                                    cx,
                                )
                            })
                            .log_err();
                    }
                })
                .detach();
            } else {
                self.start_approved_session(
                    scenario,
                    task_context,
                    active_buffer,
                    Some(tree),
                    window,
                    cx,
                );
            }
            return;
        }
        self.start_approved_session(
            scenario,
            task_context,
            active_buffer,
            worktree_id,
            window,
            cx,
        );
    }

    fn start_approved_session(
        &mut self,
        scenario: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dap_store = self.project.read(cx).dap_store();
        let Some(adapter) = DapRegistry::global(cx).adapter(&scenario.adapter) else {
            return;
        };
        if scenario.adapter.as_ref() == dap::JAVA_JDT
            && worktree_id
                .and_then(|id| self.project.read(cx).worktree_for_id(id, cx))
                .is_none()
        {
            drop(window.prompt(
                gpui::PromptLevel::Warning,
                ui::t("Java project changed. Refresh to continue."),
                None,
                &[ui::t("OK")],
                cx,
            ));
            return;
        }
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
        let worktree = worktree_id.or_else(|| {
            active_buffer
                .as_ref()
                .and_then(|buffer| buffer.read(cx).file())
                .map(|f| f.worktree_id(cx))
        });

        let Some(worktree) = worktree
            .and_then(|id| self.project.read(cx).worktree_for_id(id, cx))
            .or_else(|| self.project.read(cx).visible_worktrees(cx).next())
        else {
            log::debug!("Could not find a worktree to spawn the debug session in");
            return;
        };

        self.debug_scenario_scheduled_last = true;
        if let Some(inventory) = self
            .project
            .read(cx)
            .task_store()
            .read(cx)
            .task_inventory()
            .cloned()
        {
            inventory.update(cx, |inventory, _| {
                inventory.scenario_scheduled(
                    scenario.clone(),
                    task_context.clone(),
                    worktree_id,
                    active_buffer.as_ref().map(|buffer| buffer.downgrade()),
                );
            })
        }
        let task = cx.spawn_in(window, {
            let session = session.clone();
            async move |this, cx| {
                let debug_session =
                    Self::register_session(this.clone(), session.clone(), true, cx).await?;
                let definition = debug_session
                    .update_in(cx, |debug_session, window, cx| {
                        debug_session.running_state().update(cx, |running, cx| {
                            if scenario.build.is_some()
                                || scenario.adapter.as_ref() == dap::JAVA_JDT
                            {
                                running.scenario = Some(scenario.clone());
                                running.scenario_context = Some(DebugScenarioContext {
                                    active_buffer: active_buffer
                                        .as_ref()
                                        .map(|entity| entity.downgrade()),
                                    task_context: task_context.clone(),
                                    worktree_id,
                                });
                            };
                            running.resolve_scenario(
                                scenario,
                                task_context,
                                active_buffer,
                                worktree_id,
                                window,
                                cx,
                            )
                        })
                    })?
                    .await?;
                dap_store
                    .update(cx, |dap_store, cx| {
                        dap_store.boot_session(session.clone(), definition, worktree, cx)
                    })
                    .await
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
        let task_store = workspace.project().read(cx).task_store().clone();
        let Some(task_inventory) = task_store.read(cx).task_inventory() else {
            return;
        };
        let workspace = self.workspace.clone();
        let Some((scenario, context)) = task_inventory.read(cx).last_scheduled_scenario().cloned()
        else {
            window.defer(cx, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        NewProcessModal::show(workspace, window, NewProcessMode::Debug, None, cx);
                    })
                    .ok();
            });
            return;
        };

        let DebugScenarioContext {
            task_context,
            worktree_id,
            active_buffer,
        } = context;

        let active_buffer = active_buffer.and_then(|buffer| buffer.upgrade());

        self.start_session(
            scenario,
            task_context,
            active_buffer,
            worktree_id,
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
        let prior = this.update_in(cx, |panel, window, cx| {
            if panel.layout.is_some() || panel.has_live_session(cx) {
                return None;
            }
            let workspace = panel.workspace.upgrade()?;
            let position = panel.position(window, cx);
            let dock = workspace.read(cx).dock_at_position(position).clone();
            let visible = dock.read(cx).is_open();
            let active = dock
                .read(cx)
                .active_panel()
                .map(|panel| panel.persistent_name().to_owned());
            let focus = window.focused(cx).map(|focus| focus.downgrade());
            Some((position, dock, visible, active, focus))
        })?;
        let debug_session = register_session_inner(&this, session, cx).await?;

        let workspace = this.update_in(cx, |this, window, cx| {
            if focus {
                this.activate_session(debug_session.clone(), window, cx);
            }

            this.workspace.clone()
        })?;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<Self>(window, cx);
        })?;
        if let Some((position, dock, visible, panel, focus)) = prior {
            this.update_in(cx, |this, window, cx| {
                let watch = cx.observe(&dock, |this, dock, cx| {
                    // Once the user changes the destination dock, reopening
                    // the debugger later must not restore an older layout.
                    if !dock
                        .read(cx)
                        .visible_panel()
                        .is_some_and(|panel| panel.panel_id() == cx.entity_id())
                    {
                        this.layout = None;
                    }
                });
                if this.position(window, cx) == position {
                    this.layout = Some(DebugLayout {
                        position,
                        visible,
                        panel,
                        focus,
                        _watch: watch,
                    });
                }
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
            let dock = workspace.read(cx).dock_at_position(layout.position).clone();
            if !dock
                .read(cx)
                .visible_panel()
                .is_some_and(|current| current.panel_id() == panel.entity_id())
            {
                return;
            }
            let restore_focus = focus.contains_focused(window, cx);
            dock.update(cx, |dock, cx| {
                if !layout.visible {
                    dock.set_open(false, window, cx);
                } else if let Some(name) = layout.panel
                    && let Some(index) = dock.panel_index_for_persistent_name(&name, cx)
                {
                    dock.activate_panel(index, window, cx);
                }
            });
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
                return;
            };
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
                    panel.start_session(scenario, context, None, Some(tree), window, cx)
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

    pub(crate) fn top_controls_strip(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let active_session = self.active_session.clone();
        let focus_handle = self.focus_handle.clone();
        let is_side = self.position(window, cx).axis() == gpui::Axis::Horizontal;
        let div = h_flex();

        let new_session_button = || {
            IconButton::new("debug-new-session", IconName::Plus)
                .icon_size(IconSize::Small)
                .on_click({
                    move |_, window, cx| window.dispatch_action(crate::Start.boxed_clone(), cx)
                })
                .tooltip({
                    let focus_handle = focus_handle.clone();
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            ui::t("Start Debug Session"),
                            &crate::Start,
                            &focus_handle,
                            cx,
                        )
                    }
                })
        };

        let edit_debug_json_button = || {
            IconButton::new("debug-edit-debug-json", IconName::Code)
                .icon_size(IconSize::Small)
                .on_click(|_, window, cx| {
                    window.dispatch_action(zed_actions::OpenProjectDebugTasks.boxed_clone(), cx);
                })
                .tooltip(Tooltip::text(ui::t("Edit debug.json")))
        };

        let documentation_button = || {
            IconButton::new("debug-open-documentation", IconName::CircleHelp)
                .icon_size(IconSize::Small)
                .on_click(move |_, _, cx| cx.open_url("https://zed.dev/docs/debugger"))
                .tooltip(Tooltip::text(ui::t("Open Documentation")))
        };

        let logs_button = || {
            IconButton::new("debug-open-logs", IconName::Notepad)
                .icon_size(IconSize::Small)
                .on_click(move |_, window, cx| {
                    window.dispatch_action(debugger_tools::OpenDebugAdapterLogs.boxed_clone(), cx)
                })
                .tooltip(Tooltip::text(ui::t("Open Debug Adapter Logs")))
        };

        let close_bottom_panel_button = {
            h_flex().pl_0p5().gap_1().child(Divider::vertical()).child(
                IconButton::new("debug-close-panel", IconName::Close)
                    .icon_size(IconSize::Small)
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(workspace::ToggleBottomDock.boxed_clone(), cx)
                    })
                    .tooltip(Tooltip::text(ui::t("Close Panel"))),
            )
        };

        let thread_status = active_session
            .as_ref()
            .map(|session| session.read(cx).running_state())
            .and_then(|state| state.read(cx).thread_status(cx))
            .unwrap_or(project::debugger::session::ThreadStatus::Exited);

        Some(
            div.w_full()
                .py_1()
                .px_1p5()
                .justify_between()
                .flex_wrap()
                .gap_y_1()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .when(is_side, |this| {
                    this.gap_1().min_h(Tab::container_height(cx))
                })
                .child(
                    h_flex().justify_between().child(
                        h_flex().gap_1().w_full().when_some(
                            active_session
                                .as_ref()
                                .map(|session| session.read(cx).running_state()),
                            |this, running_state| {
                                let capabilities = running_state.read(cx).capabilities(cx);
                                let supports_detach =
                                    running_state.read(cx).session().read(cx).is_attached();

                                this.map(|this| {
                                    if thread_status == ThreadStatus::Running {
                                        this.child(
                                            IconButton::new("debug-pause", IconName::DebugPause)
                                                .icon_size(IconSize::Small)
                                                .on_click(window.listener_for(
                                                    running_state,
                                                    |this, _, _window, cx| {
                                                        this.pause_thread(cx);
                                                    },
                                                ))
                                                .tooltip({
                                                    let focus_handle = focus_handle.clone();
                                                    move |_window, cx| {
                                                        Tooltip::for_action_in(
                                                            ui::t("Pause Program"),
                                                            &Pause,
                                                            &focus_handle,
                                                            cx,
                                                        )
                                                    }
                                                }),
                                        )
                                    } else {
                                        let continue_button = IconButton::new(
                                            "debug-continue",
                                            IconName::DebugContinue,
                                        )
                                        .icon_size(IconSize::Small)
                                        .disabled(thread_status != ThreadStatus::Stopped)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, _window, cx| {
                                                this.continue_program(cx);
                                            },
                                        ))
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    ui::t("Continue Program"),
                                                    &Continue,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        });

                                        this.child(continue_button).when(
                                            capabilities
                                                .supports_single_thread_execution_requests
                                                .unwrap_or_default(),
                                            |this| {
                                                this.child(
                                                    IconButton::new(
                                                        "debug-continue-thread",
                                                        IconName::DebugContinueThread,
                                                    )
                                                    .icon_size(IconSize::Small)
                                                    .disabled(
                                                        thread_status != ThreadStatus::Stopped,
                                                    )
                                                    .on_click(window.listener_for(
                                                        running_state,
                                                        |this, _, _window, cx| {
                                                            this.continue_thread(cx);
                                                        },
                                                    ))
                                                    .tooltip({
                                                        let focus_handle = focus_handle.clone();
                                                        move |_window, cx| {
                                                            Tooltip::for_action_in(
                                                                ui::t("Continue Thread"),
                                                                &ContinueThread,
                                                                &focus_handle,
                                                                cx,
                                                            )
                                                        }
                                                    }),
                                                )
                                            },
                                        )
                                    }
                                })
                                .child(
                                    IconButton::new("step-over", IconName::DebugStepOver)
                                        .icon_size(IconSize::Small)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, _window, cx| {
                                                this.step_over(cx);
                                            },
                                        ))
                                        .disabled(thread_status != ThreadStatus::Stopped)
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    ui::t("Step Over"),
                                                    &StepOver,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        }),
                                )
                                .child(
                                    IconButton::new("step-into", IconName::DebugStepInto)
                                        .icon_size(IconSize::Small)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, window, cx| {
                                                this.step_into(window, cx);
                                            },
                                        ))
                                        .disabled(thread_status != ThreadStatus::Stopped)
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    ui::t("Step In"),
                                                    &StepInto,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        }),
                                )
                                .child(
                                    IconButton::new("step-out", IconName::DebugStepOut)
                                        .icon_size(IconSize::Small)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, _window, cx| {
                                                this.step_out(cx);
                                            },
                                        ))
                                        .disabled(thread_status != ThreadStatus::Stopped)
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    ui::t("Step Out"),
                                                    &StepOut,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        }),
                                )
                                .child(Divider::vertical())
                                .child(
                                    IconButton::new("debug-restart", IconName::RotateCcw)
                                        .icon_size(IconSize::Small)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, window, cx| {
                                                this.rerun_session(window, cx);
                                            },
                                        ))
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    ui::t("Rerun Session"),
                                                    &RerunSession,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        }),
                                )
                                .child(
                                    IconButton::new("debug-stop", IconName::Power)
                                        .icon_size(IconSize::Small)
                                        .on_click(window.listener_for(
                                            running_state,
                                            |this, _, _window, cx| {
                                                if this.session().read(cx).is_building() {
                                                    this.session().update(cx, |session, cx| {
                                                        session.shutdown(cx).detach()
                                                    });
                                                } else {
                                                    this.stop_thread(cx);
                                                }
                                            },
                                        ))
                                        .disabled(active_session.as_ref().is_none_or(|session| {
                                            session.read(cx).session(cx).read(cx).is_terminated()
                                        }))
                                        .tooltip({
                                            let focus_handle = focus_handle.clone();
                                            let label = if capabilities
                                                .supports_terminate_threads_request
                                                .unwrap_or_default()
                                            {
                                                ui::t("Terminate Thread")
                                            } else {
                                                ui::t("Terminate All Threads")
                                            };
                                            move |_window, cx| {
                                                Tooltip::for_action_in(
                                                    label,
                                                    &Stop,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            }
                                        }),
                                )
                                .when(supports_detach, |div| {
                                    div.child(
                                        IconButton::new("debug-disconnect", IconName::DebugDetach)
                                            .disabled(
                                                thread_status != ThreadStatus::Stopped
                                                    && thread_status != ThreadStatus::Running,
                                            )
                                            .icon_size(IconSize::Small)
                                            .on_click(window.listener_for(
                                                running_state,
                                                |this, _, _, cx| {
                                                    this.detach_client(cx);
                                                },
                                            ))
                                            .tooltip({
                                                let focus_handle = focus_handle.clone();
                                                move |_window, cx| {
                                                    Tooltip::for_action_in(
                                                        ui::t("Detach"),
                                                        &Detach,
                                                        &focus_handle,
                                                        cx,
                                                    )
                                                }
                                            }),
                                    )
                                })
                                .when(
                                    cx.has_flag::<DebuggerHistoryFeatureFlag>(),
                                    |this| {
                                        this.child(Divider::vertical()).child(
                                            SplitButton::new(
                                                self.render_history_button(
                                                    &running_state,
                                                    thread_status,
                                                    window,
                                                ),
                                                self.render_history_toggle_button(
                                                    thread_status,
                                                    &running_state,
                                                )
                                                .into_any_element(),
                                            )
                                            .style(ui::SplitButtonStyle::Outlined),
                                        )
                                    },
                                )
                            },
                        ),
                    ),
                )
                .child(
                    h_flex()
                        .flex_grow(1.0)
                        .justify_end()
                        .gap_0p5()
                        .child(
                            h_flex().when_some(
                                active_session
                                    .as_ref()
                                    .map(|session| session.read(cx).running_state())
                                    .cloned(),
                                |this, running_state| {
                                    let threads = running_state.update(cx, |running_state, cx| {
                                        let session = running_state.session();
                                        session.read(cx).is_started().then(|| {
                                            session.update(cx, |session, cx| session.threads(cx))
                                        })
                                    });

                                    let thread_dropdown = threads.and_then(|threads| {
                                        self.render_thread_dropdown(
                                            &running_state,
                                            threads,
                                            window,
                                            cx,
                                        )
                                    });

                                    this.when_some(thread_dropdown, |this, dropdown| {
                                        this.child(dropdown).when(!is_side, |this| {
                                            this.gap_0p5().child(Divider::vertical())
                                        })
                                    })
                                },
                            ),
                        )
                        .child(
                            h_flex()
                                .gap_0p5()
                                .children(self.render_session_menu(
                                    self.active_session(),
                                    self.running_state(cx),
                                    window,
                                    cx,
                                ))
                                .child(new_session_button())
                                .child(edit_debug_json_button())
                                .child(documentation_button())
                                .child(logs_button())
                                .when(!is_side, |this| this.child(close_bottom_panel_button)),
                        ),
                ),
        )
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
                let relative_path = if dir.ends_with(RelPath::from_unix_str(".vscode").unwrap()) {
                    dir.join(RelPath::from_unix_str("launch.json").unwrap())
                } else {
                    dir.join(RelPath::from_unix_str("debug.json").unwrap())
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

    fn render_history_button(
        &self,
        running_state: &Entity<RunningState>,
        thread_status: ThreadStatus,
        window: &mut Window,
    ) -> ButtonLike {
        ButtonLike::new_rounded_left("debug-back-in-history")
            .layer(ElevationIndex::ModalSurface)
            .child(Icon::new(IconName::HistoryRerun).size(IconSize::Small))
            .disabled(
                thread_status == ThreadStatus::Running || thread_status == ThreadStatus::Stepping,
            )
            .tooltip(Tooltip::text(ui::t("Step Back in Session History")))
            .on_click(window.listener_for(running_state, |this, _, _window, cx| {
                this.session().update(cx, |session, cx| {
                    let ix = session
                        .active_snapshot_index()
                        .unwrap_or_else(|| session.historic_snapshots().len());

                    session.select_historic_snapshot(Some(ix.saturating_sub(1)), cx);
                })
            }))
    }

    fn render_history_toggle_button(
        &self,
        thread_status: ThreadStatus,
        running_state: &Entity<RunningState>,
    ) -> impl IntoElement {
        let chevron_button_size = rems_from_px(20_f32);
        PopoverMenu::new("debug-back-in-history-menu")
            .trigger(
                ButtonLike::new_rounded_right("debug-back-in-history-menu-trigger")
                    .layer(ElevationIndex::ModalSurface)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .disabled(
                        thread_status == ThreadStatus::Running
                            || thread_status == ThreadStatus::Stepping,
                    )
                    .width(chevron_button_size)
                    .height(chevron_button_size.into())
                    .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu({
                let running_state = running_state.clone();
                move |window, cx| {
                    let handler =
                        |ix: Option<usize>, running_state: Entity<RunningState>, cx: &mut App| {
                            running_state.update(cx, |state, cx| {
                                state.session().update(cx, |session, cx| {
                                    session.select_historic_snapshot(ix, cx);
                                })
                            })
                        };

                    let running_state = running_state.clone();
                    Some(ContextMenu::build(
                        window,
                        cx,
                        move |mut context_menu, _window, cx| {
                            let history = running_state
                                .read(cx)
                                .session()
                                .read(cx)
                                .historic_snapshots();

                            context_menu = context_menu.entry(ui::t("Current State"), None, {
                                let running_state = running_state.clone();
                                move |_window, cx| {
                                    handler(None, running_state.clone(), cx);
                                }
                            });

                            if !history.is_empty() {
                                context_menu = context_menu.separator();
                            }

                            for (ix, _) in history.iter().enumerate().rev() {
                                context_menu =
                                    context_menu.entry(format!("history-{}", ix + 1), None, {
                                        let running_state = running_state.clone();
                                        move |_window, cx| {
                                            handler(Some(ix), running_state.clone(), cx);
                                        }
                                    });
                            }

                            context_menu
                        },
                    ))
                }
            })
            .anchor(Anchor::TopRight)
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
                SessionStateEvent::Shutdown(_) => this.restore_debug_layout(window, cx),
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
            .child(h_flex().children(self.top_controls_strip(window, cx)))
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
                move |_: &FocusBreakpointList, window, cx| {
                    this.update(cx, |this, cx| {
                        this.activate_item(DebuggerPaneItem::BreakpointList, window, cx);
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
                            Button::new("edit-debug-settings", ui::t("Edit debug.json"))
                                .start_icon(
                                    Icon::new(IconName::Code)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(
                                        zed_actions::OpenProjectDebugTasks.boxed_clone(),
                                        cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("open-debugger-docs", ui::t("Debugger Docs"))
                                .start_icon(
                                    Icon::new(IconName::Book)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(|_, _, cx| cx.open_url("https://zed.dev/docs/debugger")),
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

    fn active_thread_state(&self, cx: &App) -> Option<ThreadStatus> {
        let session = self.0.read(cx).active_session()?;
        let thread = session.read(cx).running_state().read(cx).thread_id()?;
        session.read(cx).session(cx).read(cx).thread_state(thread)
    }
}
