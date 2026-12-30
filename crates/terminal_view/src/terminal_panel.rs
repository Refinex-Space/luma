mod run_panel;

#[cfg(any(test, feature = "test-support"))]
pub use run_panel::RunSnapshot;
pub use run_panel::{RunPanel, add_run_panel};

use std::{cmp, path::PathBuf, process::ExitStatus, rc::Rc, sync::Arc, time::Duration};

use crate::{
    TerminalView, default_working_directory,
    persistence::{
        SerializedItems, SerializedPaneGroup, SerializedTerminalPanel, deserialize_terminal_panel,
        serialize_pane_group,
    },
};
use breadcrumbs::Breadcrumbs;
use collections::HashMap;
use db::kvp::KeyValueStore;
use futures::channel::oneshot;
use gpui::{
    Action, Anchor, App, AsyncApp, AsyncWindowContext, Context, Entity, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement, Pixels, Render, Styled, Task, TaskExt, WeakEntity,
    Window, actions,
};
use itertools::Itertools;
use project::{Fs, Project};

use settings::{Settings, TerminalDockPosition};
use task::{RevealStrategy, RevealTarget, Shell, ShellBuilder, SpawnInTerminal, TaskId};
use terminal::{TaskStatus, Terminal, terminal_settings::TerminalSettings};
use ui::{
    ButtonLike, Clickable, CommonAnimationExt, ContextMenu, FluentBuilder, PopoverMenu,
    SplitButton, Toggleable, Tooltip, prelude::*,
};
use util::{ResultExt, defer};
use workspace::{
    ActivateNextPane, ActivatePane, ActivatePaneDown, ActivatePaneLeft, ActivatePaneRight,
    ActivatePaneUp, ActivatePreviousPane, DraggedTab, ItemId, MoveItemToPane,
    MoveItemToPaneInDirection, MovePaneDown, MovePaneLeft, MovePaneRight, MovePaneUp, Pane,
    PaneGroup, SplitDirection, SplitDown, SplitLeft, SplitMode, SplitRight, SplitUp, SwapPaneDown,
    SwapPaneLeft, SwapPaneRight, SwapPaneUp, ToggleZoom, Workspace,
    dock::{DockPosition, Panel, PanelActivity, PanelCount, PanelEvent, PanelHandle, PanelStatus},
    item::SerializableItem,
    move_active_item, pane,
    tasks::{RunningTaskControl, TaskLaunch, TaskRun},
};

use anyhow::{Result, anyhow};

const TERMINAL_PANEL_KEY: &str = "TerminalPanel";

actions!(
    terminal_panel,
    [
        /// Toggles the terminal panel.
        Toggle,
        /// Toggles focus on the terminal panel.
        ToggleFocus,
        /// Shows the task consoles in this workspace.
        ShowRun,
        /// Stops the selected task instance in the Run tool window.
        StopSelectedRun,
        /// Resolves and restarts the selected run configuration.
        RestartSelectedRun,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _: &mut Context<Workspace>| {
            workspace.register_action(TerminalPanel::new_terminal);
            workspace.register_action(TerminalPanel::open_terminal);
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    workspace.toggle_panel_focus::<TerminalPanel>(window, cx);
                }
            });
            workspace.register_action(|workspace, _: &Toggle, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    if !workspace.toggle_panel_focus::<TerminalPanel>(window, cx) {
                        workspace.close_panel::<TerminalPanel>(window, cx);
                    }
                }
            });
        },
    )
    .detach();
}

#[cfg(feature = "test-support")]
pub fn completed_display_task(
    workspace: &Workspace,
    label: &str,
    output: &[u8],
    exit: ExitStatus,
    window: &mut Window,
    cx: &mut App,
) -> Result<Entity<TerminalView>> {
    let terminal = cx.new(|cx| {
        terminal::TerminalBuilder::new_display_only(
            terminal::terminal_settings::CursorShape::default(),
            terminal::terminal_settings::AlternateScroll::On,
            None,
            window.window_handle().window_id().as_u64(),
            cx.background_executor(),
            util::paths::PathStyle::local(),
        )
        .subscribe(cx)
    });
    terminal.update(cx, |terminal, cx| {
        terminal.write_output(output, cx);
        terminal.complete_display_task_for_test(label, exit, cx)
    })?;
    Ok(cx.new(|cx| {
        TerminalView::new(
            terminal,
            workspace.weak_handle(),
            workspace.database_id(),
            workspace.project().downgrade(),
            window,
            cx,
        )
        .with_read_only(true)
    }))
}

struct TaskRequest {
    task: SpawnInTerminal,
    launch: Option<TaskLaunch>,
}

impl TaskRequest {
    fn create(
        self,
        project: &mut Project,
        cx: &mut Context<Project>,
    ) -> Task<Result<Entity<Terminal>>> {
        let application = self
            .launch
            .as_ref()
            .and_then(TaskLaunch::java_application)
            .cloned();
        let revoked = self
            .launch
            .as_ref()
            .map(TaskLaunch::cancellation_flag)
            .unwrap_or_default();
        let check = move |project: &Project, cx: &mut App| {
            if self
                .launch
                .as_ref()
                .is_some_and(|launch| !launch.permits(project, cx))
            {
                return Err(anyhow!(ui::t(
                    "Task configuration or workspace access changed"
                )));
            }
            Ok(())
        };
        if let Some(application) = application {
            project.create_java_application_terminal(application, revoked, check, cx)
        } else {
            project.create_guarded_terminal_task(self.task, revoked, check, cx)
        }
    }
}

struct TerminalControl {
    terminal: WeakEntity<Terminal>,
    id: TaskId,
}

impl TerminalControl {
    fn matches(&self, terminal: &Terminal) -> bool {
        terminal.task().is_some_and(|state| {
            state.spawned_task.id == self.id
                && state.status == TaskStatus::Running
                && state.stop_reason.is_none()
        })
    }
}

impl RunningTaskControl for TerminalControl {
    fn can_stop(&self, cx: &App) -> bool {
        self.terminal
            .upgrade()
            .is_some_and(|terminal| self.matches(terminal.read(cx)))
    }

    fn stop(&self, cx: &mut App) -> bool {
        self.terminal.upgrade().is_some_and(|terminal| {
            terminal.update(cx, |terminal, cx| {
                if !self.matches(terminal) || !terminal.request_task_stop() {
                    return false;
                }
                cx.emit(terminal::Event::Wakeup);
                true
            })
        })
    }
}

pub struct TerminalPanel {
    pub(crate) active_pane: Entity<Pane>,
    pub(crate) center: PaneGroup,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    fs: Arc<dyn Fs>,
    workspace: WeakEntity<Workspace>,
    pending_serialization: Task<Option<()>>,
    pending_terminals_to_add: usize,
    // Center launches, replacements and splits also need their original
    // window, but must not suppress an empty dock's default shell.
    pending_window_operations: Rc<()>,
    restoring: bool,
    _restoration: Task<()>,
    deferred_tasks: HashMap<TaskId, Task<()>>,
    active: bool,
    window_binding: WindowBinding,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowBinding {
    Attached,
    Suspended,
    PanesInstalled,
}

impl TerminalPanel {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project();
        let pane = new_terminal_pane(workspace.weak_handle(), project.clone(), false, window, cx);
        let center = PaneGroup::new(pane.clone());
        let terminal_panel = Self {
            project: project.downgrade(),
            center,
            active_pane: pane,
            focus_handle: cx.focus_handle(),
            fs: workspace.app_state().fs.clone(),
            workspace: workspace.weak_handle(),
            pending_serialization: Task::ready(None),
            pending_terminals_to_add: 0,
            pending_window_operations: Rc::new(()),
            restoring: false,
            _restoration: Task::ready(()),
            deferred_tasks: HashMap::default(),
            active: false,
            window_binding: if workspace.persistence_suspended() {
                WindowBinding::Suspended
            } else {
                WindowBinding::Attached
            },
        };
        terminal_panel.apply_tab_bar_buttons(&terminal_panel.active_pane, cx);
        terminal_panel
    }

    pub(crate) fn apply_tab_bar_buttons(
        &self,
        terminal_pane: &Entity<Pane>,
        cx: &mut Context<Self>,
    ) {
        terminal_pane.update(cx, |pane, cx| {
            pane.set_render_tab_bar_buttons(cx, move |pane, window, cx| {
                let split_context = pane
                    .active_item()
                    .and_then(|item| item.downcast::<TerminalView>())
                    .map(|terminal_view| terminal_view.read(cx).focus_handle.clone());
                let has_focused_rename_editor = pane
                    .active_item()
                    .and_then(|item| item.downcast::<TerminalView>())
                    .is_some_and(|view| view.read(cx).rename_editor_is_focused(window, cx));
                if !pane.has_focus(window, cx)
                    && !pane.context_menu_focused(window, cx)
                    && !has_focused_rename_editor
                {
                    return (None, None);
                }
                let focus_handle = pane.focus_handle(cx);
                let right_children = h_flex()
                    .gap(DynamicSpacing::Base02.rems(cx))
                    .child(
                        PopoverMenu::new("terminal-tab-bar-popover-menu")
                            .trigger_with_tooltip(
                                IconButton::new("plus", IconName::Plus).icon_size(IconSize::Small),
                                Tooltip::text(ui::t("New…")),
                            )
                            .anchor(Anchor::TopRight)
                            .with_handle(pane.new_item_context_menu_handle.clone())
                            .menu(move |window, cx| {
                                let focus_handle = focus_handle.clone();
                                let menu = ContextMenu::build(window, cx, |menu, _, _| {
                                    menu.context(focus_handle.clone())
                                        .action(
                                            ui::t("New Terminal"),
                                            workspace::NewTerminal::default().boxed_clone(),
                                        )
                                        // We want the focus to go back to terminal panel once task modal is dismissed,
                                        // hence we focus that first. Otherwise, we'd end up without a focused element, as
                                        // context menu will be gone the moment we spawn the modal.
                                        .action(
                                            ui::t("Spawn Task"),
                                            zed_actions::Spawn::modal().boxed_clone(),
                                        )
                                });

                                Some(menu)
                            }),
                    )
                    .child(
                        PopoverMenu::new("terminal-pane-tab-bar-split")
                            .trigger_with_tooltip(
                                IconButton::new("terminal-pane-split", IconName::Split)
                                    .icon_size(IconSize::Small),
                                Tooltip::text(ui::t("Split Pane")),
                            )
                            .anchor(Anchor::TopRight)
                            .with_handle(pane.split_item_context_menu_handle.clone())
                            .menu({
                                move |window, cx| {
                                    ContextMenu::build(window, cx, |menu, _, _| {
                                        menu.when_some(
                                            split_context.clone(),
                                            |menu, split_context| menu.context(split_context),
                                        )
                                        .action(
                                            ui::t("Split Right"),
                                            SplitRight::default().boxed_clone(),
                                        )
                                        .action(
                                            ui::t("Split Left"),
                                            SplitLeft::default().boxed_clone(),
                                        )
                                        .action(ui::t("Split Up"), SplitUp::default().boxed_clone())
                                        .action(
                                            ui::t("Split Down"),
                                            SplitDown::default().boxed_clone(),
                                        )
                                    })
                                    .into()
                                }
                            }),
                    )
                    .child({
                        let zoomed = pane.is_zoomed();
                        IconButton::new("toggle_zoom", IconName::Maximize)
                            .icon_size(IconSize::Small)
                            .toggle_state(zoomed)
                            .selected_icon(IconName::Minimize)
                            .on_click(cx.listener(|pane, _, window, cx| {
                                pane.toggle_zoom(&workspace::ToggleZoom, window, cx);
                            }))
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action(
                                    if zoomed {
                                        ui::t("Zoom Out")
                                    } else {
                                        ui::t("Zoom In")
                                    },
                                    &ToggleZoom,
                                    cx,
                                )
                            })
                    })
                    .into_any_element()
                    .into();
                (None, right_children)
            });
        });
    }

    fn serialization_key(workspace: &Workspace) -> Option<String> {
        workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())
            .map(Self::key_for_id)
    }

    fn key_for_id(id: String) -> String {
        format!("{TERMINAL_PANEL_KEY:?}-{id:?}")
    }

    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        let terminal_panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| TerminalPanel::new(workspace, window, cx))
        })?;

        workspace
            .update(&mut cx, |workspace, _| {
                workspace.set_terminal_provider(TerminalProvider(terminal_panel.clone()))
            })
            .ok();

        terminal_panel.update_in(&mut cx, |panel, window, cx| {
            // A provisional workspace already has a session key. Delayed restoration
            // could otherwise see the newly attached database and start a second shell.
            if panel.window_binding != WindowBinding::Attached {
                return;
            }
            panel.restoring = true;
            panel._restoration = cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |terminal_panel, cx| {
                    let restored =
                        Self::restore_serialized_state(workspace, terminal_panel.clone(), cx)
                            .await
                            .log_err()
                            .unwrap_or(false);
                    let default_shell_task = terminal_panel
                        .update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.finish_restoration(restored, window, cx)
                        })
                        .ok()
                        .flatten();
                    if let Some(task) = default_shell_task {
                        task.await.log_err();
                    }
                }
            });
        })?;

        Ok(terminal_panel)
    }

    fn finish_restoration(
        &mut self,
        restored: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<WeakEntity<Terminal>>>> {
        self.restoring = false;
        let has_terminals = self
            .center
            .panes()
            .into_iter()
            .any(|pane| pane.read(cx).items_len() > 0);
        if restored || has_terminals {
            self.serialize(cx);
        }
        cx.notify();
        if self.active && self.has_no_terminals(cx) {
            let working_directory = self
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
                .ok()
                .flatten();
            Some(self.spawn_shell(false, working_directory, None, window, cx))
        } else {
            None
        }
    }

    async fn restore_serialized_state(
        workspace: WeakEntity<Workspace>,
        terminal_panel: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        let mut restored = false;
        if let Some((database_id, serialization_key, kvp)) = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .database_id()
                    .zip(TerminalPanel::serialization_key(workspace))
                    .map(|(id, key)| (id, key, KeyValueStore::global(cx)))
            })
            .ok()
            .flatten()
            && let Some(serialized_panel) = cx
                .background_spawn(async move { kvp.read_kvp(&serialization_key) })
                .await
                .log_err()
                .flatten()
                .map(|panel| serde_json::from_str::<SerializedTerminalPanel>(&panel))
                .transpose()
                .log_err()
                .flatten()
        {
            let started_at = std::time::Instant::now();
            let deserialized = workspace
                .update_in(cx, |workspace, window, cx| {
                    deserialize_terminal_panel(
                        workspace.weak_handle(),
                        workspace.project().clone(),
                        database_id,
                        serialized_panel,
                        terminal_panel.clone(),
                        window,
                        cx,
                    )
                })?
                .await;
            if let Some(restored_terminals) = deserialized.log_err() {
                restored = restored_terminals > 0;
                log::debug!(
                    "terminal panel: restored {restored_terminals} serialized terminal(s) in {:?}",
                    started_at.elapsed()
                );
            }
        }

        // Since panels/docks are loaded outside from the workspace, we cleanup here, instead of through the workspace.
        let cleanup = workspace.update_in(cx, |workspace, window, cx| {
            let alive_item_ids = terminal_panel.upgrade().map(|terminal_panel| {
                terminal_panel
                    .read(cx)
                    .center
                    .panes()
                    .into_iter()
                    .flat_map(|pane| pane.read(cx).items())
                    .map(|item| item.item_id().as_u64() as ItemId)
                    .collect::<Vec<_>>()
            });
            alive_item_ids
                .zip(workspace.database_id())
                .map(|(alive_item_ids, workspace_id)| {
                    let cleanup_task =
                        TerminalView::cleanup(workspace_id, alive_item_ids.clone(), window, cx);
                    (cleanup_task, alive_item_ids)
                })
        })?;
        if let Some((cleanup_task, alive_item_ids)) = cleanup {
            cleanup_task.await.log_err();
            terminal_panel
                .update(cx, |terminal_panel, cx| {
                    let terminals_to_reserialize = terminal_panel
                        .center
                        .panes()
                        .into_iter()
                        .flat_map(|pane| {
                            pane.read(cx)
                                .items()
                                .filter(|item| {
                                    !alive_item_ids.contains(&(item.item_id().as_u64() as ItemId))
                                })
                                .filter_map(|item| item.act_as::<TerminalView>(cx))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>();
                    for terminal_view in terminals_to_reserialize {
                        terminal_view.update(cx, |terminal_view, cx| {
                            terminal_view.mark_needs_serialize(cx)
                        });
                    }
                })
                .ok();
        }

        let should_focus = workspace
            .update_in(cx, |workspace, window, cx| {
                !workspace.has_active_modal(window, cx)
                    && terminal_panel.upgrade().is_some_and(|terminal_panel| {
                        workspace.active_item(cx).is_none()
                            && workspace
                                .is_dock_at_position_open(terminal_panel.position(window, cx), cx)
                    })
            })
            .unwrap_or(false);
        if should_focus {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.active_pane.update(cx, |pane, cx| {
                        pane.focus_active_item(window, cx);
                    });
                })
                .ok();
        }
        Ok(restored)
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            pane::Event::ActivateItem { .. } => self.serialize(cx),
            pane::Event::RemovedItem { item } => {
                // The workspace only emits item events for its center panes, so
                // forward them for the terminal panel's panes too, letting
                // listeners like the tab switcher see terminals being closed.
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |_, cx| {
                        cx.emit(workspace::Event::ItemRemoved {
                            item_id: item.item_id(),
                        })
                    });
                }
                self.serialize(cx);
            }
            pane::Event::Remove { focus_on_pane } => {
                let pane_count_before_removal = self.center.panes().len();
                let _removal_result = self.center.remove(pane);
                if pane_count_before_removal == 1 {
                    self.center.first_pane().update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    });
                    cx.emit(PanelEvent::Close);
                } else if let Some(focus_on_pane) =
                    focus_on_pane.as_ref().or_else(|| self.center.panes().pop())
                {
                    focus_on_pane.focus_handle(cx).focus(window, cx);
                }
            }
            pane::Event::ZoomIn => {
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(true, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomIn);
                cx.notify();
            }
            pane::Event::ZoomOut => {
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomOut);
                cx.notify();
            }
            pane::Event::AddItem { item } => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        item.added_to_pane(workspace, pane.clone(), window, cx);
                        cx.emit(workspace::Event::ItemAdded {
                            item: item.boxed_clone(),
                        });
                    })
                }
                self.serialize(cx);
            }
            &pane::Event::Split { direction, mode } => {
                match mode {
                    SplitMode::ClonePane | SplitMode::EmptyPane => {
                        let clone = matches!(mode, SplitMode::ClonePane);
                        let pending = self.pending_window_operations.clone();
                        let new_pane = self.new_pane_with_active_terminal(clone, window, cx);
                        let pane = pane.clone();
                        cx.spawn_in(window, async move |panel, cx| {
                            let _pending = pending;
                            let Some(new_pane) = new_pane.await else {
                                return;
                            };
                            panel
                                .update_in(cx, |panel, window, cx| {
                                    panel.center.split(&pane, &new_pane, direction);
                                    window.focus(&new_pane.focus_handle(cx), cx);
                                })
                                .ok();
                        })
                        .detach();
                    }
                    SplitMode::MovePane => {
                        let Some(item) =
                            pane.update(cx, |pane, cx| pane.take_active_item(window, cx))
                        else {
                            return;
                        };
                        let Ok(project) = self
                            .workspace
                            .update(cx, |workspace, _| workspace.project().clone())
                        else {
                            return;
                        };
                        let new_pane =
                            new_terminal_pane(self.workspace.clone(), project, false, window, cx);
                        new_pane.update(cx, |pane, cx| {
                            pane.add_item(item, true, true, None, window, cx);
                        });
                        self.center.split(&pane, &new_pane, direction);
                        window.focus(&new_pane.focus_handle(cx), cx);
                    }
                };
            }
            pane::Event::Focus => {
                self.active_pane = pane.clone();
            }
            pane::Event::ItemPinned | pane::Event::ItemUnpinned => {
                self.serialize(cx);
            }

            _ => {}
        }
    }

    fn new_pane_with_active_terminal(
        &mut self,
        clone: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Pane>>> {
        if self.window_binding != WindowBinding::Attached {
            return Task::ready(None);
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let workspace = workspace.read(cx);
        let database_id = workspace.database_id();
        let weak_workspace = self.workspace.clone();
        let project = workspace.project().clone();
        let active_pane = &self.active_pane;
        let terminal_view = if clone {
            active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
        } else {
            None
        };
        let working_directory = if clone {
            terminal_view
                .as_ref()
                .and_then(|terminal_view| {
                    terminal_view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .working_directory()
                })
                .or_else(|| default_working_directory(workspace, cx))
        } else {
            default_working_directory(workspace, cx)
        };

        let is_zoomed = if clone {
            active_pane.read(cx).is_zoomed()
        } else {
            false
        };
        cx.spawn_in(window, async move |panel, cx| {
            let terminal = project
                .update(cx, |project, cx| match terminal_view {
                    Some(view) => project.clone_terminal(
                        &view.read(cx).terminal.clone(),
                        cx,
                        working_directory,
                    ),
                    None => project.create_terminal_shell(working_directory, cx),
                })
                .await
                .log_err()?;

            panel
                .update_in(cx, move |terminal_panel, window, cx| {
                    let terminal_view = Box::new(cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            weak_workspace.clone(),
                            database_id,
                            project.downgrade(),
                            window,
                            cx,
                        )
                    }));
                    let pane = new_terminal_pane(weak_workspace, project, is_zoomed, window, cx);
                    terminal_panel.apply_tab_bar_buttons(&pane, cx);
                    pane.update(cx, |pane, cx| {
                        pane.add_item(terminal_view, true, true, None, window, cx);
                    });
                    Some(pane)
                })
                .ok()
                .flatten()
        })
    }

    pub fn open_terminal(
        workspace: &mut Workspace,
        action: &workspace::OpenTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |panel, cx| {
                panel.add_terminal_shell(
                    action.local,
                    Some(action.working_directory.clone()),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    pub fn spawn_task(
        &mut self,
        task: &SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        self.spawn_task_internal(task, None, window, cx)
    }

    fn spawn_task_internal(
        &mut self,
        task: &SpawnInTerminal,
        launch: Option<TaskLaunch>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        // A queued provider can outlive the panel's ownership of the project.
        if self.window_binding != WindowBinding::Attached {
            return Task::ready(Err(anyhow!(ui::t(
                "Task configuration or workspace access changed"
            ))));
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Err(anyhow!("failed to read workspace")));
        };

        let project = workspace.read(cx).project().read(cx);

        if project.is_via_collab() {
            return Task::ready(Err(anyhow!("cannot spawn tasks as a guest")));
        }

        if let Some(application) = launch.as_ref().and_then(TaskLaunch::java_application) {
            if !project.is_local() || project.is_shared() || application.task() != *task {
                return Task::ready(Err(anyhow!(ui::t(
                    "Task configuration or workspace access changed"
                ))));
            }
            // Only a verified application can bypass shell preparation. Its
            // public task metadata has no command and cannot be replayed.
            return self.spawn_in_new_terminal(
                TaskRequest {
                    task: task.clone(),
                    launch,
                },
                window,
                cx,
            );
        }

        let remote_client = project.remote_client();
        let is_windows = project.path_style(cx).is_windows();
        let remote_shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell());

        let shell = if let Some(remote_shell) = remote_shell
            && task.shell == Shell::System
        {
            Shell::Program(remote_shell)
        } else {
            task.shell.clone()
        };

        let task = if project.manages_java_task(task, cx) {
            task.clone()
        } else {
            prepare_task_for_spawn(task, &shell, is_windows)
        };

        let request = TaskRequest { task, launch };
        let task = &request.task;
        if task.id.0.is_empty() || (task.allow_concurrent_runs && task.use_new_terminal) {
            return self.spawn_in_new_terminal(request, window, cx);
        }

        let terminals = self.terminals_for_task(&task.id, cx);
        let Some((_, view)) = terminals.last().cloned() else {
            return self.spawn_in_new_terminal(request, window, cx);
        };
        let previous = view.read(cx).terminal().downgrade();
        let pending = terminals
            .iter()
            .filter_map(|(_, view)| {
                let terminal = view.read(cx).terminal();
                terminal
                    .read(cx)
                    .task()
                    .is_some_and(|state| state.status == TaskStatus::Running)
                    .then(|| terminal.downgrade())
            })
            .collect::<Vec<_>>();
        if task.allow_concurrent_runs {
            if pending.contains(&previous) {
                return self.spawn_in_new_terminal(request, window, cx);
            }
            return self.replace_terminal(request, view, window, cx);
        }

        let (tx, rx) = oneshot::channel();
        self.deferred_tasks.insert(
            task.id.clone(),
            cx.spawn_in(window, async move |terminal_panel, cx| {
                wait_for_terminals_tasks(pending, cx).await;
                let task = terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                    if request.task.use_new_terminal
                        || view.read(cx).terminal().downgrade() != previous
                    {
                        terminal_panel.spawn_in_new_terminal(request, window, cx)
                    } else {
                        terminal_panel.replace_terminal(request, view, window, cx)
                    }
                });
                if let Ok(task) = task {
                    tx.send(task.await).ok();
                }
            }),
        );

        cx.spawn(async move |_, _| rx.await?)
    }

    fn spawn_in_new_terminal(
        &mut self,
        request: TaskRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = request.task.reveal;
        match request.task.reveal_target {
            RevealTarget::Center => self
                .workspace
                .update(cx, |workspace, cx| {
                    let run = request.launch.as_ref().map(TaskLaunch::console_run);
                    Self::add_center_terminal_internal(workspace, run, window, cx, |project, cx| {
                        request.create(project, cx)
                    })
                })
                .unwrap_or_else(|error| Task::ready(Err(error))),
            RevealTarget::Dock => self.add_task_request(request, reveal, window, cx),
        }
    }

    /// Create a new Terminal in the current working directory or the user's home directory
    fn new_terminal(
        workspace: &mut Workspace,
        action: &workspace::NewTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let center_pane = workspace.active_pane();
        let center_pane_has_focus = center_pane.focus_handle(cx).contains_focused(window, cx);
        let active_center_item_is_terminal = center_pane
            .read(cx)
            .active_item()
            .is_some_and(|item| item.downcast::<TerminalView>().is_some());

        if center_pane_has_focus && active_center_item_is_terminal {
            let working_directory = default_working_directory(workspace, cx);
            let local = action.local;
            Self::add_center_terminal(workspace, window, cx, move |project, cx| {
                if local {
                    project.create_local_terminal(cx)
                } else {
                    project.create_terminal_shell(working_directory, cx)
                }
            })
            .detach_and_log_err(cx);
            return;
        }

        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |this, cx| {
                this.add_terminal_shell(
                    action.local,
                    default_working_directory(workspace, cx),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    fn terminals_for_task(
        &self,
        id: &TaskId,
        cx: &App,
    ) -> Vec<(Entity<Pane>, Entity<TerminalView>)> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };

        let pane_terminal_views = |pane: Entity<Pane>| {
            pane.read(cx)
                .items()
                .filter_map(|item| item.act_as::<TerminalView>(cx))
                .filter(|view| {
                    let view = view.read(cx);
                    !view.read_only
                        && !view.preparing_transfer
                        && view.workspace == self.workspace
                        && view.project == self.project
                        && view
                            .terminal()
                            .read(cx)
                            .task()
                            .is_some_and(|task| &task.spawned_task.id == id)
                })
                .map(move |view| (pane.clone(), view))
        };

        self.center
            .panes()
            .into_iter()
            .cloned()
            .flat_map(pane_terminal_views)
            .chain(
                workspace
                    .read(cx)
                    .panes()
                    .iter()
                    .cloned()
                    .flat_map(pane_terminal_views),
            )
            .sorted_by_key(|(_, view)| {
                (
                    view.read(cx).task_run.as_ref().map(TaskRun::id),
                    view.entity_id(),
                )
            })
            .collect()
    }

    pub fn add_center_terminal(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
        create_terminal: impl FnOnce(
            &mut Project,
            &mut Context<Project>,
        ) -> Task<Result<Entity<Terminal>>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        Self::add_center_terminal_internal(workspace, None, window, cx, create_terminal)
    }

    fn add_center_terminal_internal(
        workspace: &mut Workspace,
        run: Option<TaskRun>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
        create_terminal: impl FnOnce(
            &mut Project,
            &mut Context<Project>,
        ) -> Task<Result<Entity<Terminal>>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        if !is_enabled_in_workspace(workspace, cx) {
            return Task::ready(Err(anyhow!(
                "terminal not yet supported for remote projects"
            )));
        }
        let project = workspace.project().downgrade();
        cx.spawn_in(window, async move |workspace, cx| {
            // A center launch may be requested from an update of this same
            // panel. Acquire the guard after that update, before invoking the
            // process factory, and hold it until the tab has been installed.
            let _pending = workspace.update(cx, |workspace, cx| {
                anyhow::ensure!(
                    !workspace.persistence_suspended(),
                    ui::t("Task configuration or workspace access changed")
                );
                anyhow::Ok(
                    workspace
                        .panel::<Self>(cx)
                        .map(|panel| panel.read(cx).pending_window_operations.clone()),
                )
            })??;
            let terminal = project.update(cx, create_terminal)?.await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let terminal_view = cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        workspace.database_id(),
                        workspace.project().downgrade(),
                        window,
                        cx,
                    );
                    view.task_run = run;
                    view
                });
                // Don't steal focus from an open modal (e.g. the command palette):
                // a background terminal can finish starting up after the user has
                // moved on, and focusing it would dismiss whatever they opened.
                let focus_item = !workspace.has_active_modal(window, cx);
                workspace.add_item_to_active_pane(
                    Box::new(terminal_view),
                    None,
                    focus_item,
                    window,
                    cx,
                );
            })?;
            Ok(terminal.downgrade())
        })
    }

    pub fn add_terminal_task(
        &mut self,
        task: SpawnInTerminal,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        self.add_task_request(
            TaskRequest { task, launch: None },
            reveal_strategy,
            window,
            cx,
        )
    }

    fn add_task_request(
        &mut self,
        request: TaskRequest,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        let run = request.launch.as_ref().map(TaskLaunch::console_run);
        let initial_focus = window.focused(cx);
        self.spawn_pending_terminal(window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for remote projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = project
                .update(cx, |project, cx| request.create(project, cx))
                .await?;
            let pane = terminal_panel
                .read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone())?;
            workspace.update_in(cx, |workspace, window, cx| {
                let panel = workspace.panel::<RunPanel>(cx);
                let use_run = run.as_ref().is_some_and(|run| {
                    panel.as_ref().is_some_and(|panel| {
                        run.module().is_some()
                            || panel.focus_handle(cx).contains_focused(window, cx)
                    })
                });
                let terminal_view = cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        workspace.database_id(),
                        workspace.project().downgrade(),
                        window,
                        cx,
                    );
                    view.task_run = run;
                    view
                });

                if use_run && let Some(panel) = panel {
                    let id = terminal_view.entity_id();
                    pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(terminal_view), true, false, None, window, cx);
                    });
                    if reveal_strategy != RevealStrategy::Never
                        && !workspace.persistence_suspended()
                        && !workspace.has_active_modal(window, cx)
                        && window.focused(cx) == initial_focus
                    {
                        panel.update(cx, |panel, cx| panel.select_console(workspace, id, cx));
                        workspace.open_panel::<RunPanel>(window, cx);
                    }
                    return terminal.downgrade();
                }

                let take_focus = reveal_strategy == RevealStrategy::Always
                    && !workspace.has_active_modal(window, cx);
                match reveal_strategy {
                    RevealStrategy::Always if take_focus => {
                        workspace.focus_panel::<Self>(window, cx);
                    }
                    RevealStrategy::Always | RevealStrategy::NoFocus => {
                        workspace.open_panel::<Self>(window, cx);
                    }
                    RevealStrategy::Never => {}
                }

                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(terminal_view), true, take_focus, None, window, cx);
                });

                terminal.downgrade()
            })
        })
    }

    fn add_terminal_shell(
        &mut self,
        force_local: bool,
        cwd: Option<PathBuf>,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        self.spawn_shell(force_local, cwd, Some(reveal_strategy), window, cx)
    }

    fn spawn_shell(
        &mut self,
        force_local: bool,
        cwd: Option<PathBuf>,
        requested_reveal: Option<RevealStrategy>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        self.spawn_pending_terminal(window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for collaborative projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = if force_local {
                project
                    .update(cx, |project, cx| project.create_local_terminal(cx))
                    .await
            } else {
                project
                    .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                    .await
            };

            let pane = terminal_panel
                .read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone())?;
            match terminal {
                Ok(terminal) => workspace.update_in(cx, |workspace, window, cx| {
                    let terminal_view = Box::new(cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            workspace.weak_handle(),
                            workspace.database_id(),
                            workspace.project().downgrade(),
                            window,
                            cx,
                        )
                    }));

                    // A shell started by activating an empty tool must not reveal it
                    // again if the user moved to a different tab while it started.
                    let auto_focus = requested_reveal.is_none()
                        && terminal_panel
                            .upgrade()
                            .is_some_and(|panel| panel.read(cx).active)
                        && (!workspace.is_agent_mode()
                            || workspace.agent_panel_tab_active(Self::persistent_name(), cx))
                        && pane.read(cx).has_focus(window, cx);
                    let reveal_strategy = requested_reveal.unwrap_or(RevealStrategy::Never);
                    let take_focus = (auto_focus || reveal_strategy == RevealStrategy::Always)
                        && !workspace.has_active_modal(window, cx);
                    match reveal_strategy {
                        RevealStrategy::Always if take_focus => {
                            workspace.focus_panel::<Self>(window, cx);
                        }
                        RevealStrategy::Always | RevealStrategy::NoFocus => {
                            workspace.open_panel::<Self>(window, cx);
                        }
                        RevealStrategy::Never => {}
                    }

                    pane.update(cx, |pane, cx| {
                        pane.add_item(terminal_view, true, take_focus, None, window, cx);
                    });

                    terminal.downgrade()
                }),
                Err(error) => {
                    pane.update_in(cx, |pane, window, cx| {
                        let focus = pane.has_focus(window, cx);
                        let failed_to_spawn = cx.new(|cx| FailedToSpawnTerminal {
                            error: error.to_string(),
                            focus_handle: cx.focus_handle(),
                        });
                        pane.add_item(Box::new(failed_to_spawn), true, focus, None, window, cx);
                    })?;
                    Err(error)
                }
            }
        })
    }

    fn spawn_pending_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        create_terminal: impl AsyncFnOnce(
            WeakEntity<Self>,
            &mut AsyncWindowContext,
        ) -> Result<WeakEntity<Terminal>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        if self.window_binding != WindowBinding::Attached {
            return Task::ready(Err(anyhow!(ui::t(
                "Task configuration or workspace access changed"
            ))));
        }
        self.pending_terminals_to_add += 1;
        cx.notify();
        let decrement_when_cancelled = defer({
            let terminal_panel = cx.weak_entity();
            let cx = cx.to_async();
            move || {
                cx.spawn(async move |cx| {
                    terminal_panel
                        .update(cx, |terminal_panel, cx| {
                            terminal_panel.finish_pending_terminal(cx)
                        })
                        .ok();
                })
                .detach();
            }
        });
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let result = create_terminal(terminal_panel.clone(), cx).await;
            decrement_when_cancelled.abort();
            terminal_panel
                .update(cx, |terminal_panel, cx| {
                    terminal_panel.finish_pending_terminal(cx);
                    if result.is_ok() {
                        terminal_panel.serialize(cx);
                    }
                })
                .ok();
            result
        })
    }

    fn finish_pending_terminal(&mut self, cx: &mut Context<Self>) {
        self.pending_terminals_to_add = self.pending_terminals_to_add.saturating_sub(1);
        cx.notify();
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        if self.restoring || self.window_binding != WindowBinding::Attached {
            return;
        }
        let Some(serialization_key) = self
            .workspace
            .read_with(cx, |workspace, _| {
                TerminalPanel::serialization_key(workspace)
            })
            .ok()
            .flatten()
        else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        self.pending_serialization = cx.spawn(async move |terminal_panel, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let terminal_panel = terminal_panel.upgrade()?;
            let items = terminal_panel.update(cx, |terminal_panel, cx| {
                SerializedItems::WithSplits(serialize_pane_group(
                    &terminal_panel.center,
                    &terminal_panel.active_pane,
                    cx,
                ))
            });
            let serialized = cx
                .background_spawn(async move {
                    serde_json::to_string(&SerializedTerminalPanel {
                        items,
                        active_item_id: None,
                    })
                })
                .await
                .log_err()?;
            // Enqueue on the foreground executor so cancellation of an old
            // panel cannot race a later submission from the destination.
            kvp.write_kvp(serialization_key, serialized).await.log_err()
        });
    }

    fn replace_terminal(
        &self,
        request: TaskRequest,
        terminal_to_replace: Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = request.task.reveal;
        let task_id = request.task.id.clone();
        let run = request.launch.as_ref().map(TaskLaunch::console_run);
        let tracked = run.is_some();
        let initial_focus = window.focused(cx);
        let previous = terminal_to_replace.read(cx).terminal().downgrade();
        let task_workspace = self.workspace.clone();
        let pending = self.pending_window_operations.clone();
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let _pending = pending;
            let project = terminal_panel.update(cx, |this, cx| {
                this.workspace
                    .update(cx, |workspace, _| workspace.project().clone())
            })??;
            let new_terminal = project
                .update(cx, |project, cx| request.create(project, cx))
                .await?;
            // The tab may have moved, closed or been reused while creating the process.
            let (task_pane, in_dock) = terminal_panel.update(cx, |panel, cx| {
                anyhow::ensure!(
                    panel.window_binding == WindowBinding::Attached,
                    ui::t("Task configuration or workspace access changed")
                );
                let (pane, _) = panel
                    .terminals_for_task(&task_id, cx)
                    .into_iter()
                    .find(|(_, view)| *view == terminal_to_replace)
                    .ok_or_else(|| anyhow!(ui::t("Failed to retrieve terminal pane")))?;
                let in_dock = panel
                    .center
                    .panes()
                    .iter()
                    .any(|candidate| **candidate == pane);
                anyhow::Ok((pane, in_dock))
            })??;
            terminal_to_replace.update_in(cx, |terminal_to_replace, window, cx| {
                anyhow::ensure!(
                    terminal_to_replace.terminal().downgrade() == previous,
                    ui::t("Task configuration or workspace access changed")
                );
                terminal_to_replace.set_terminal(new_terminal.clone(), window, cx);
                terminal_to_replace.task_run = run;
                anyhow::Ok(())
            })??;

            task_workspace.update_in(cx, |workspace, window, cx| {
                if reveal == RevealStrategy::Never
                    || workspace.persistence_suspended()
                    || workspace.has_active_modal(window, cx)
                    || initial_focus != window.focused(cx)
                {
                    return anyhow::Ok(());
                }
                if tracked
                    && let Some(panel) = workspace.panel::<RunPanel>(cx)
                    && panel.focus_handle(cx).contains_focused(window, cx)
                {
                    panel.update(cx, |panel, cx| {
                        panel.select_console(workspace, terminal_to_replace.entity_id(), cx)
                    });
                    return Ok(());
                }
                let take_focus = reveal == RevealStrategy::Always;
                if in_dock {
                    let index = task_pane
                        .read(cx)
                        .index_for_item(&terminal_to_replace)
                        .ok_or_else(|| anyhow!(ui::t("Failed to retrieve terminal pane")))?;
                    terminal_panel.update(cx, |panel, _| panel.active_pane = task_pane.clone())?;
                    workspace.reveal_panel::<Self>(window, cx);
                    task_pane.update(cx, |pane, cx| {
                        pane.activate_item(index, true, take_focus, window, cx)
                    });
                } else if take_focus {
                    anyhow::ensure!(
                        workspace.activate_item(&terminal_to_replace, true, true, window, cx),
                        ui::t("Failed to retrieve terminal pane")
                    );
                }
                Ok(())
            })??;

            Ok(new_terminal.downgrade())
        })
    }

    fn has_no_terminals(&self, cx: &App) -> bool {
        self.active_pane.read(cx).items_len() == 0 && self.pending_terminals_to_add == 0
    }

    /// Returns all panes in the terminal panel.
    pub fn panes(&self) -> Vec<&Entity<Pane>> {
        self.center.panes()
    }

    /// Returns all non-empty terminal selections from all terminal views in all panes.
    pub fn terminal_selections(&self, cx: &App) -> Vec<String> {
        self.center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx).items().filter_map(|item| {
                    let terminal_view = item.downcast::<crate::TerminalView>()?;
                    terminal_view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .selection_text()
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
            })
            .collect()
    }

    fn is_enabled(&self, cx: &App) -> bool {
        // Tool tabs resolve their icon during a Workspace update.
        self.project
            .upgrade()
            .is_some_and(|project| project.read(cx).supports_terminal(cx))
    }

    fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
        {
            window.focus(&pane.focus_handle(cx), cx);
        } else {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.activate_pane_in_direction(direction, window, cx)
                })
                .ok();
        }
    }

    fn swap_pane_in_direction(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if let Some(to) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
            .cloned()
        {
            self.center.swap(&self.active_pane, &to);
            cx.notify();
        }
    }

    fn move_pane_to_border(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if self
            .center
            .move_to_border(&self.active_pane, direction)
            .unwrap()
        {
            cx.notify();
        }
    }
}

/// Prepares a `SpawnInTerminal` by computing the command, args, and command_label
/// based on the shell configuration. This is a pure function that can be tested
/// without spawning actual terminals.
pub fn prepare_task_for_spawn(
    task: &SpawnInTerminal,
    shell: &Shell,
    is_windows: bool,
) -> SpawnInTerminal {
    let builder = ShellBuilder::new(shell, is_windows);
    let command_label = builder.command_label(task.command.as_deref().unwrap_or(""));
    let (command, args) = builder.build_no_quote(task.command.clone(), &task.args);

    SpawnInTerminal {
        command_label,
        command: Some(command),
        args,
        ..task.clone()
    }
}

fn is_enabled_in_workspace(workspace: &Workspace, cx: &App) -> bool {
    workspace.project().read(cx).supports_terminal(cx)
}

pub fn new_terminal_pane(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    zoomed: bool,
    window: &mut Window,
    cx: &mut Context<TerminalPanel>,
) -> Entity<Pane> {
    let terminal_panel = cx.entity();
    let pane = cx.new(|cx| {
        let mut pane = Pane::new(
            workspace.clone(),
            project.clone(),
            Default::default(),
            None,
            workspace::NewTerminal::default().boxed_clone(),
            false,
            window,
            cx,
        );
        pane.set_zoomed(zoomed, cx);
        pane.display_nav_history_buttons(None);
        pane.set_should_display_tab_bar(|_, _| true);
        pane.set_zoom_out_on_close(false);

        let split_closure_terminal_panel = terminal_panel.downgrade();
        pane.set_can_split(Some(Arc::new(move |pane, dragged_item, _window, cx| {
            if let Some(tab) = dragged_item.downcast_ref::<DraggedTab>() {
                let is_current_pane = tab.pane == cx.entity();
                let Some(can_drag_away) = split_closure_terminal_panel
                    .read_with(cx, |terminal_panel, _| {
                        let current_panes = terminal_panel.center.panes();
                        !current_panes.contains(&&tab.pane)
                            || current_panes.len() > 1
                            || (!is_current_pane || pane.items_len() > 1)
                    })
                    .ok()
                else {
                    return false;
                };
                if can_drag_away {
                    let item = if is_current_pane {
                        pane.item_for_index(tab.ix)
                    } else {
                        tab.pane.read(cx).item_for_index(tab.ix)
                    };
                    if let Some(item) = item {
                        return item.downcast::<TerminalView>().is_some();
                    }
                }
            }
            false
        })));

        let toolbar = pane.toolbar().clone();
        if let Some(callbacks) = cx.try_global::<workspace::PaneSearchBarCallbacks>() {
            let languages = Some(project.read(cx).languages().clone());
            (callbacks.setup_search_bar)(languages, &toolbar, window, cx);
        }
        let breadcrumbs = cx.new(|_| Breadcrumbs::new());
        toolbar.update(cx, |toolbar, cx| {
            toolbar.add_item(breadcrumbs, window, cx);
        });

        pane
    });

    cx.subscribe_in(&pane, window, TerminalPanel::handle_pane_event)
        .detach();
    cx.observe(&pane, |_, _, cx| cx.notify()).detach();

    pane
}

async fn wait_for_terminals_tasks(pending: Vec<WeakEntity<Terminal>>, cx: &mut AsyncApp) {
    // A terminal publishes one exit status. A second receiver here could steal
    // it from the workspace's completion handler and leave a phantom run.
    while pending.iter().any(|terminal| {
        terminal
            .read_with(cx, |terminal, _| {
                terminal
                    .task()
                    .is_some_and(|state| state.status == TaskStatus::Running)
            })
            .unwrap_or(false)
    }) {
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
}

struct FailedToSpawnTerminal {
    error: String,
    focus_handle: FocusHandle,
}

impl Focusable for FailedToSpawnTerminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FailedToSpawnTerminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popover_menu = PopoverMenu::new("settings-popover")
            .trigger(
                IconButton::new("icon-button-popover", IconName::ChevronDown)
                    .icon_size(IconSize::XSmall),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |context_menu, _, _| {
                    context_menu
                        .action(
                            ui::t("Open Settings"),
                            zed_actions::OpenSettings.boxed_clone(),
                        )
                        .action(
                            ui::t("Edit settings.json"),
                            zed_actions::OpenSettingsFile.boxed_clone(),
                        )
                }))
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            });

        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .p_4()
            .items_center()
            .justify_center()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .max_w_112()
                    .items_center()
                    .justify_center()
                    .text_center()
                    .child(Label::new(ui::t("Failed to spawn terminal")))
                    .child(
                        Label::new(self.error.to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .mb_4(),
                    )
                    .child(SplitButton::new(
                        ButtonLike::new("open-settings-ui")
                            .child(Label::new(ui::t("Edit Settings")).size(LabelSize::Small))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(zed_actions::OpenSettings.boxed_clone(), cx);
                            }),
                        popover_menu.into_any_element(),
                    )),
            )
    }
}

impl EventEmitter<()> for FailedToSpawnTerminal {}

impl workspace::Item for FailedToSpawnTerminal {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        SharedString::new_static(ui::t("Failed to spawn terminal"))
    }
}

impl EventEmitter<PanelEvent> for TerminalPanel {}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let registrar = cx
            .try_global::<workspace::PaneSearchBarCallbacks>()
            .map(|callbacks| {
                (callbacks.wrap_div_with_search_actions)(div(), self.active_pane.clone())
            })
            .unwrap_or_else(div);
        let no_items_in_panes = self
            .center
            .panes()
            .into_iter()
            .all(|pane| pane.read(cx).items_len() == 0);
        let waiting_for_terminals = self.restoring || self.pending_terminals_to_add > 0;
        let restoring_placeholder = (waiting_for_terminals && no_items_in_panes).then(|| {
            let label = if self.restoring {
                ui::t("Restoring terminals…")
            } else {
                ui::t("Starting terminal…")
            };
            h_flex()
                .absolute()
                .inset_0()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .color(Color::Muted)
                        .size(IconSize::Small)
                        .with_rotate_animation(2),
                )
                .child(Label::new(label).color(Color::Muted))
        });
        self.workspace
            .update(cx, |workspace, cx| {
                registrar
                    .track_focus(&self.focus_handle)
                    .size_full()
                    .relative()
                    .child(self.center.render(
                        workspace.zoomed_item(),
                        None,
                        &workspace::PaneRenderContext {
                            follower_states: &HashMap::default(),
                            active_call: workspace.active_call(),
                            active_pane: &self.active_pane,
                            app_state: workspace.app_state(),
                            project: workspace.project(),
                            workspace: &workspace.weak_handle(),
                        },
                        window,
                        cx,
                    ))
                    .children(restoring_placeholder)
            })
            .ok()
            .map(|div| {
                div.on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneLeft, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Left, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneRight, window, cx| {
                        terminal_panel.activate_pane_in_direction(
                            SplitDirection::Right,
                            window,
                            cx,
                        );
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneUp, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Up, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneDown, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Down, window, cx);
                    })
                })
                .on_action(
                    cx.listener(|terminal_panel, _action: &ActivateNextPane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(ix) = panes
                            .iter()
                            .position(|pane| **pane == terminal_panel.active_pane)
                        {
                            let next_ix = (ix + 1) % panes.len();
                            window.focus(&panes[next_ix].focus_handle(cx), cx);
                        }
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, _action: &ActivatePreviousPane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(ix) = panes
                            .iter()
                            .position(|pane| **pane == terminal_panel.active_pane)
                        {
                            let prev_ix = cmp::min(ix.wrapping_sub(1), panes.len() - 1);
                            window.focus(&panes[prev_ix].focus_handle(cx), cx);
                        }
                    },
                ))
                .on_action(
                    cx.listener(|terminal_panel, action: &ActivatePane, window, cx| {
                        let panes = terminal_panel.center.panes();
                        if let Some(&pane) = panes.get(action.0) {
                            window.focus(&pane.read(cx).focus_handle(cx), cx);
                        } else {
                            let pending = terminal_panel.pending_window_operations.clone();
                            let future =
                                terminal_panel.new_pane_with_active_terminal(true, window, cx);
                            cx.spawn_in(window, async move |terminal_panel, cx| {
                                let _pending = pending;
                                if let Some(new_pane) = future.await {
                                    _ = terminal_panel.update_in(
                                        cx,
                                        |terminal_panel, window, cx| {
                                            terminal_panel.center.split(
                                                &terminal_panel.active_pane,
                                                &new_pane,
                                                SplitDirection::Right,
                                            );
                                            let new_pane = new_pane.read(cx);
                                            window.focus(&new_pane.focus_handle(cx), cx);
                                        },
                                    );
                                }
                            })
                            .detach();
                        }
                    }),
                )
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneLeft, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneRight, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneUp, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneDown, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Down, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneLeft, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneRight, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneUp, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneDown, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Down, cx);
                }))
                .on_action(
                    cx.listener(|terminal_panel, action: &MoveItemToPane, window, cx| {
                        let Some(&target_pane) =
                            terminal_panel.center.panes().get(action.destination)
                        else {
                            return;
                        };
                        move_active_item(
                            &terminal_panel.active_pane,
                            target_pane,
                            action.focus,
                            true,
                            window,
                            cx,
                        );
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, action: &MoveItemToPaneInDirection, window, cx| {
                        let source_pane = &terminal_panel.active_pane;
                        if let Some(destination_pane) = terminal_panel
                            .center
                            .find_pane_in_direction(source_pane, action.direction, cx)
                        {
                            move_active_item(
                                source_pane,
                                destination_pane,
                                action.focus,
                                true,
                                window,
                                cx,
                            );
                        };
                    },
                ))
            })
            .unwrap_or_else(|| div())
    }
}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn include_task_status(activity: PanelActivity, task: TaskStatus) -> PanelActivity {
    // A running task should remain visible even if an older tab failed. Once
    // all tasks exit, a successful tab cannot mask a failure or missing result.
    match (activity, task) {
        (PanelActivity::Running, _) | (_, TaskStatus::Running) => PanelActivity::Running,
        (PanelActivity::Failed, _) | (_, TaskStatus::Completed { success: false }) => {
            PanelActivity::Failed
        }
        (PanelActivity::Unknown, _) | (_, TaskStatus::Unknown) => PanelActivity::Unknown,
        (PanelActivity::Stopped, _) => PanelActivity::Stopped,
        (_, TaskStatus::Completed { success: true }) => PanelActivity::Completed,
    }
}

fn include_run_status(
    activity: PanelActivity,
    status: TaskStatus,
    stop_requested: bool,
) -> PanelActivity {
    if stop_requested && status != TaskStatus::Running {
        match activity {
            PanelActivity::Running | PanelActivity::Failed | PanelActivity::Unknown => activity,
            _ => PanelActivity::Stopped,
        }
    } else {
        include_task_status(activity, status)
    }
}

impl Panel for TerminalPanel {
    fn validate_window_restore(&self, id: workspace::WorkspaceId, cx: &App) -> Result<()> {
        fn empty(group: &SerializedPaneGroup) -> bool {
            match group {
                SerializedPaneGroup::Pane(pane) => {
                    pane.children.is_empty() && pane.active_item.is_none()
                }
                SerializedPaneGroup::Group { children, .. } => children.iter().all(empty),
            }
        }
        let key = Self::key_for_id(i64::from(id).to_string());
        let Some(saved) = KeyValueStore::global(cx).read_kvp(&key)? else {
            return Ok(());
        };
        let layout: SerializedTerminalPanel = serde_json::from_str(&saved)?;
        anyhow::ensure!(
            layout.active_item_id.is_none()
                && match &layout.items {
                    SerializedItems::NoSplits(ids) => ids.is_empty(),
                    SerializedItems::WithSplits(group) => empty(group),
                },
            "saved terminals require normal workspace restoration"
        );
        Ok(())
    }

    fn window_panes(&self, cx: &App) -> Result<Option<(PaneGroup, Entity<Pane>)>> {
        anyhow::ensure!(
            !self.restoring
                && self._restoration.is_ready()
                && self.pending_terminals_to_add == 0
                && Rc::strong_count(&self.pending_window_operations) == 1
                && self.deferred_tasks.values().all(Task::is_ready),
            "terminal panel has unfinished operations"
        );
        anyhow::ensure!(
            self.center
                .panes()
                .into_iter()
                .all(|pane| pane.read(cx).items().all(|item| {
                    item.downcast::<TerminalView>().is_some_and(|view| {
                        let view = view.read(cx);
                        view.workspace == self.workspace && view.project == self.project
                    })
                })),
            "terminal panel contains an unavailable tab"
        );
        Ok(Some((self.center.clone(), self.active_pane.clone())))
    }

    fn create_window_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Entity<Pane>> {
        anyhow::ensure!(
            self.window_binding == WindowBinding::Suspended,
            "terminal panel is attached"
        );
        let project = self
            .project
            .upgrade()
            .ok_or_else(|| anyhow!("terminal project closed"))?;
        let pane = new_terminal_pane(self.workspace.clone(), project, false, window, cx);
        self.apply_tab_bar_buttons(&pane, cx);
        Ok(pane)
    }

    fn set_window_panes(
        &mut self,
        center: PaneGroup,
        active: Entity<Pane>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.window_binding == WindowBinding::Suspended
                && center.first_pane() == self.active_pane
                && center.root.contains_pane(&active),
            "invalid terminal panel window layout"
        );
        self.center = center;
        self.active_pane = active;
        self.window_binding = WindowBinding::PanesInstalled;
        cx.notify();
        Ok(())
    }

    fn window_binding_changed(
        &mut self,
        attached: bool,
        _previous: Option<Entity<Self>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !attached {
            self.window_binding = WindowBinding::Suspended;
            self.pending_serialization = Task::ready(None);
            return;
        }
        // Dock restoration may immediately activate an empty pane. Wait until it
        // has finished so that moving a project cannot launch a default shell.
        cx.defer_in(window, |panel, _, cx| {
            if panel
                .workspace
                .upgrade()
                .is_none_or(|workspace| workspace.read(cx).persistence_suspended())
            {
                return;
            }
            let transferred = panel.window_binding == WindowBinding::PanesInstalled;
            panel.window_binding = WindowBinding::Attached;
            if transferred {
                panel.serialize(cx);
            }
        });
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_pane.focus_handle(cx)
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        TerminalSettings::get_global(cx).dock.into()
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn starts_open(&self, _: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).starts_open
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left => TerminalDockPosition::Left,
                DockPosition::Bottom => TerminalDockPosition::Bottom,
                DockPosition::Right => TerminalDockPosition::Right,
            };
            settings.terminal.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = TerminalSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.terminal.get_or_insert_default().flexible = Some(flexible);
        });
    }

    fn is_zoomed(&self, _window: &Window, cx: &App) -> bool {
        self.active_pane.read(cx).is_zoomed()
    }

    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        for pane in self.center.panes() {
            pane.update(cx, |pane, cx| {
                pane.set_zoomed(zoomed, cx);
            })
        }
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let old_active = self.active;
        self.active = active;
        if !active
            || old_active == active
            || self.restoring
            || self.window_binding != WindowBinding::Attached
            || !self.has_no_terminals(cx)
        {
            return;
        }
        cx.defer_in(window, |this, window, cx| {
            if !this.active
                || this.restoring
                || this.window_binding != WindowBinding::Attached
                || !this.has_no_terminals(cx)
            {
                return;
            }
            let Ok(kind) = this
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
            else {
                return;
            };

            this.spawn_shell(false, kind, None, window, cx)
                .detach_and_log_err(cx)
        })
    }

    fn button_status(&self, cx: &App) -> PanelStatus {
        let mut status = PanelStatus::default();
        let mut count = 0;
        for pane in self.center.panes() {
            let pane = pane.read(cx);
            count += pane.items_len();
            for item in pane.items() {
                if status.unread && status.activity == PanelActivity::Running {
                    break;
                }
                if let Some(view) = item.downcast::<TerminalView>() {
                    let view = view.read(cx);
                    status.unread |= view.has_bell();
                    if let Some(task) = view.terminal().read(cx).task() {
                        status.activity = include_run_status(
                            status.activity,
                            task.status,
                            task.stop_reason.is_some(),
                        );
                    }
                } else if status.activity != PanelActivity::Running
                    && item.downcast::<FailedToSpawnTerminal>().is_some()
                {
                    status.activity = PanelActivity::Failed;
                }
            }
        }
        if count > 0 && TerminalSettings::get_global(cx).show_count_badge {
            status.count = Some(PanelCount::Terminals(count));
        }
        status
    }

    fn persistent_name() -> &'static str {
        "TerminalPanel"
    }

    fn panel_key() -> &'static str {
        TERMINAL_PANEL_KEY
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        if (self.is_enabled(cx) || !self.has_no_terminals(cx))
            && TerminalSettings::get_global(cx).button
        {
            Some(IconName::TerminalAlt)
        } else {
            None
        }
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some(ui::t("Terminal Panel"))
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(Toggle)
    }

    fn pane(&self) -> Option<Entity<Pane>> {
        Some(self.active_pane.clone())
    }

    fn activation_priority(&self) -> u32 {
        2
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.terminal.get_or_insert_default().button = Some(false);
        }))
    }
}

struct TerminalProvider(Entity<TerminalPanel>);

impl workspace::TerminalProvider for TerminalProvider {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        self.spawn_request(task, None, window, cx)
    }

    fn spawn_tracked(
        &self,
        task: SpawnInTerminal,
        launch: TaskLaunch,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        self.spawn_request(task, Some(launch), window, cx)
    }
}

impl TerminalProvider {
    fn spawn_request(
        &self,
        task: SpawnInTerminal,
        launch: Option<TaskLaunch>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        let terminal_panel = self.0.clone();
        window.spawn(cx, async move |cx| {
            let terminal = terminal_panel
                .update_in(cx, |terminal_panel, window, cx| {
                    terminal_panel.spawn_task_internal(&task, launch.clone(), window, cx)
                })
                .ok()?
                .await;
            match terminal {
                Ok(terminal) => {
                    if let Some(launch) = launch {
                        let registered = cx
                            .update(|_, cx| {
                                let control = TerminalControl {
                                    terminal: terminal.clone(),
                                    id: task.id,
                                };
                                // Installing the tab yields after the last project check.
                                // A stale run must not remain live without a stop handle.
                                if let Some(application) = launch.java_application() {
                                    let panel = terminal_panel.read(cx);
                                    let project = panel.project.clone();
                                    let current = panel.window_binding == WindowBinding::Attached
                                        && project
                                            .update(cx, |project, cx| {
                                                launch.permits(project, cx)
                                                    && application.check(project, cx).is_ok()
                                            })
                                            .unwrap_or(false);
                                    if !current {
                                        control.stop(cx);
                                        return Err(anyhow!(ui::t(
                                            "Task configuration or workspace access changed"
                                        )));
                                    }
                                }
                                launch.started(control, cx);
                                Ok(())
                            })
                            .ok()?;
                        if let Err(error) = registered {
                            return Some(Err(error));
                        }
                    }
                    let exit_status = terminal
                        .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
                        .ok()?
                        .await?;
                    Some(Ok(exit_status))
                }
                Err(e) => Some(Err(e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        num::NonZero,
        rc::Rc,
    };

    use super::*;
    use crate::persistence::SerializedPane;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use pretty_assertions::assert_eq;
    use project::FakeFs;
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, SaveIntent, WorkspaceId};

    #[test]
    fn test_prepare_empty_task() {
        let input = SpawnInTerminal::default();
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let expected_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, None);
        assert_eq!(result.shell, Shell::System);
        assert_eq!(
            result.command,
            Some(expected_shell.clone()),
            "Empty tasks should spawn a -i shell"
        );
        assert_eq!(result.args, Vec::<String>::new());
        assert_eq!(
            result.command_label, expected_shell,
            "We show the shell launch for empty commands"
        );
    }

    #[gpui::test]
    async fn test_bypass_max_tabs_limit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        set_max_tabs(cx, Some(3));

        for _ in 0..5 {
            let task = window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .unwrap();
            task.await.unwrap();
        }

        cx.run_until_parked();

        let item_count =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            item_count, 5,
            "Terminal panel should bypass max_tabs limit and have all 5 terminals"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_prepare_script_like_task() {
        let user_command = r#"REPO_URL=$(git remote get-url origin | sed -e \"s/^git@\\(.*\\):\\(.*\\)\\.git$/https:\\/\\/\\1\\/\\2/\"); COMMIT_SHA=$(git log -1 --format=\"%H\" -- \"${ZED_RELATIVE_FILE}\"); echo \"${REPO_URL}/blob/${COMMIT_SHA}/${ZED_RELATIVE_FILE}#L${ZED_ROW}-$(echo $(($(wc -l <<< \"$ZED_SELECTED_TEXT\") + $ZED_ROW - 1)))\" | xclip -selection clipboard"#.to_string();
        let expected_cwd = PathBuf::from("/some/work");

        let input = SpawnInTerminal {
            command: Some(user_command.clone()),
            cwd: Some(expected_cwd.clone()),
            ..SpawnInTerminal::default()
        };
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let system_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, Some(expected_cwd));
        assert_eq!(result.shell, Shell::System);
        assert_eq!(result.command, Some(system_shell.clone()));
        assert_eq!(
            result.args,
            vec!["-i".to_string(), "-c".to_string(), user_command.clone()],
            "User command should have been moved into the arguments, as we're spawning a new -i shell",
        );
        assert_eq!(
            result.command_label,
            format!(
                "{system_shell} {interactive}-c '{user_command}'",
                interactive = if cfg!(windows) { "" } else { "-i " }
            ),
            "We want to show to the user the entire command spawned"
        );
    }

    #[gpui::test]
    async fn renders_error_if_default_shell_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().project.shell =
                        Some(settings::Shell::Program("__nonexistent_shell__".to_owned()));
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        window_handle
            .update(cx, |_, _, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel
                            .active_pane
                            .read(cx)
                            .items()
                            .any(|item| item.downcast::<FailedToSpawnTerminal>().is_some()),
                        "should spawn `FailedToSpawnTerminal` pane"
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 0);
                    assert_eq!(
                        terminal_panel.button_status(cx).activity,
                        PanelActivity::Failed
                    );
                })
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_failed_task_spawn_does_not_leak_pending_terminal_count(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_task(
                        SpawnInTerminal {
                            command: Some("__nonexistent_program__".to_owned()),
                            ..SpawnInTerminal::default()
                        },
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 0);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_tracks_spawn_lifecycle(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task =
                        terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx);
                    assert_eq!(
                        terminal_panel.pending_terminals_to_add, 1,
                        "pending count should be incremented synchronously to avoid double default terminal spawns"
                    );
                    assert!(!terminal_panel.has_no_terminals(cx));
                    task
                })
            })
            .unwrap();
        task.await.unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_resets_when_spawn_cancelled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task = terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 1);
                    drop(task);
                })
            })
            .unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, _| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
        });
    }

    #[gpui::test]
    async fn test_load_without_serialized_state_does_not_persist_empty_state(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::load(workspace, cx.clone()).await
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();

        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert!(!terminal_panel.restoring);
            assert_eq!(terminal_panel.active_pane.read(cx).items_len(), 0);
        });
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(serialized_state, None);
    }

    #[gpui::test]
    async fn test_terminal_added_during_restore_is_serialized_after_restore(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.restoring = true;
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let suppressed_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(
            suppressed_state, None,
            "serialization should stay suppressed while the panel is restoring"
        );

        let default_shell_task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.finish_restoration(false, window, cx)
                })
            })
            .unwrap();
        assert!(
            default_shell_task.is_none(),
            "no default terminal should spawn when a terminal already exists"
        );

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert!(
            serialized_state.is_some(),
            "terminal added during restore must be serialized once restoration finishes"
        );
    }

    #[gpui::test]
    async fn test_legacy_serialized_restore_keeps_interim_terminal_active(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_item_id = terminal_panel.read_with(cx, |terminal_panel, cx| {
            let pane = terminal_panel.active_pane.read(cx);
            assert_eq!(pane.items_len(), 1);
            pane.active_item().unwrap().item_id()
        });

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items: SerializedItems::NoSplits(vec![12345]),
                        active_item_id: Some(12345),
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            let pane = terminal_panel.active_pane.read(cx);
            assert_eq!(pane.items_len(), 2);
            assert_eq!(
                pane.active_item().map(|item| item.item_id()),
                Some(interim_item_id),
                "interim terminal must stay active after a legacy format restore"
            );
        });
    }

    #[gpui::test]
    async fn test_split_restore_grafts_interim_pane(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_pane =
            terminal_panel.read_with(cx, |terminal_panel, _| terminal_panel.active_pane.clone());

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items: SerializedItems::WithSplits(SerializedPaneGroup::Pane(
                            SerializedPane {
                                active: true,
                                children: vec![12345],
                                active_item: Some(12345),
                                pinned_count: 0,
                            },
                        )),
                        active_item_id: None,
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            let panes = terminal_panel.center.panes();
            assert_eq!(
                panes.len(),
                2,
                "both the restored pane and the interim pane must survive"
            );
            let interim_panes_kept = panes.iter().filter(|pane| **pane == &interim_pane).count();
            assert_eq!(
                interim_panes_kept, 1,
                "interim pane must be grafted into the restored center"
            );
            assert_eq!(interim_pane.read(cx).items_len(), 1);
            assert_ne!(
                terminal_panel.active_pane, interim_pane,
                "unfocused interim pane must not become the active pane"
            );
        });
    }

    #[gpui::test]
    async fn test_local_terminal_in_local_project(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let result = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        true,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_ok(),
            "local terminal should successfully create in local project"
        );
    }

    struct FocusOnlyModal {
        focus_handle: gpui::FocusHandle,
    }
    impl gpui::EventEmitter<gpui::DismissEvent> for FocusOnlyModal {}
    impl gpui::Focusable for FocusOnlyModal {
        fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
            self.focus_handle.clone()
        }
    }
    impl Render for FocusOnlyModal {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::div().track_focus(&self.focus_handle)
        }
    }
    impl workspace::ModalView for FocusOnlyModal {}

    fn display_terminal(cx: &mut App) -> Entity<Terminal> {
        cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                terminal::terminal_settings::CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        })
    }

    async fn open_center_display_terminal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        workspace
            .update_in(cx, |workspace, window, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, |_, cx| {
                    gpui::Task::ready(Ok(display_terminal(cx)))
                })
            })
            .await
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_center_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.has_active_modal(window, cx));
            assert!(
                modal_focus_handle.is_focused(window),
                "the modal should hold focus before the terminal is created"
            );
        });

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |_, window, _| {
            assert!(
                modal_focus_handle.is_focused(window),
                "a background center terminal must not steal focus from an active modal"
            );
        });
    }

    #[gpui::test]
    async fn test_center_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.has_active_modal(window, cx));
            let terminal_view = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new center terminal should be the active item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new center terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a panel terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a panel terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane.read(cx).items_len(),
                1,
                "the terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new panel terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a task terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a task terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane.read(cx).items_len(),
                1,
                "the task terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new task terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new task terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_finished_restoration_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<TerminalPanel>(window, cx);
        });
        cx.run_until_parked();

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.active_item(cx).is_none()
                    && workspace
                        .is_dock_at_position_open(terminal_panel.read(cx).position(window, cx), cx),
                "the restoration focus conditions should hold, otherwise this test is vacuous"
            );
        });

        window_handle
            .update(cx, |_, window, cx| {
                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::restore_serialized_state(workspace, terminal_panel, cx).await
                })
            })
            .expect("Failed to restore serialized state")
            .await
            .expect("Failed to restore serialized state");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "finishing restoration must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "finishing restoration must not steal focus from an active modal"
            );
        });
    }

    // On Windows `echo` is a shell builtin rather than an executable, so spawning it directly fails.
    fn echo_task() -> SpawnInTerminal {
        let (command, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/C".to_owned(), "echo".to_owned()])
        } else {
            ("echo", Vec::new())
        };
        SpawnInTerminal {
            command: Some(command.to_owned()),
            args,
            ..SpawnInTerminal::default()
        }
    }

    async fn init_workspace_with_panel(
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<MultiWorkspace>, Entity<TerminalPanel>) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("Failed to initialize workspace with terminal panel");

        (window_handle, terminal_panel)
    }

    #[gpui::test]
    async fn run_panel_opens_without_a_shell_and_routes_the_configuration_action(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (window, terminals) = init_workspace_with_panel(cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let chosen = Rc::new(Cell::new(false));
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let chosen = chosen.clone();
            workspace.register_action(move |_, action: &zed_actions::Spawn, _, _| {
                assert_eq!(action, &zed_actions::Spawn::modal());
                chosen.set(true);
            });
            // The Code Quality tool also occupies the bottom dock in a full workspace.
            let peer =
                cx.new(|cx| workspace::dock::test::TestPanel::new(DockPosition::Bottom, 5, cx));
            workspace.add_panel(peer, window, cx);
            add_run_panel(workspace, zed_actions::Spawn::modal(), window, cx);
        });
        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("alt-4", ShowRun, None),
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("escape", menu::Cancel, None),
            ]);
        });
        cx.simulate_accessibility_activation();
        cx.simulate_resize(gpui::size(px(480.), px(500.)));
        cx.simulate_keystrokes("alt-4");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let workspace = workspace.read(cx);
            let panel = workspace.panel::<RunPanel>(cx).expect("run panel");
            assert!(workspace.is_panel_visible(panel.entity_id(), cx));
            assert!(panel.focus_handle(cx).contains_focused(window, cx));
            assert!(!workspace.is_panel_visible(terminals.entity_id(), cx));
            let tree = window
                .debug_a11y_tree_json()
                .expect("accessible empty state");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
            let nodes = tree["nodes"].as_object().expect("nodes");
            for label in [
                ui::t("No task results in this workspace."),
                ui::t("Choose Run Configuration"),
            ] {
                assert!(
                    nodes.values().any(|node| node["aria"]["label"] == label),
                    "{label}"
                );
            }
        });
        assert!(!chosen.get());
        cx.simulate_keystrokes("enter");
        assert!(chosen.get());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let workspace = workspace.read(cx);
            let panel = workspace.panel::<RunPanel>(cx).expect("run panel");
            assert!(!workspace.is_panel_visible(panel.entity_id(), cx));
            assert!(
                workspace
                    .active_pane()
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
            assert!(terminals.read(cx).has_no_terminals(cx));
        });
        let button = cx
            .debug_bounds("tool-button-RunPanel")
            .expect("Run tool button");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("run-panel-empty").is_some());
        cx.simulate_keystrokes("alt-4");
        cx.run_until_parked();
        assert!(cx.debug_bounds("run-panel-empty").is_none());
        assert!(terminals.read_with(cx, |terminals, cx| terminals.has_no_terminals(cx)));
    }

    fn add_display_tab(
        panel: &TerminalPanel,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<TerminalView> {
        let terminal = display_terminal(cx);
        let view = cx.new(|cx| {
            TerminalView::new(
                terminal,
                panel.workspace.clone(),
                None,
                panel.project.clone(),
                window,
                cx,
            )
        });
        pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view.clone()), true, false, None, window, cx)
        });
        view
    }

    async fn project_with_terminal_panel(
        cx: &mut TestAppContext,
    ) -> (
        Entity<MultiWorkspace>,
        Entity<TerminalPanel>,
        &mut VisualTestContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            cx.observe_new(|workspace: &mut Workspace, window, cx| {
                if workspace.persistence_suspended() {
                    assert_eq!(workspace.database_id(), None);
                    let window = window.expect("destination window");
                    workspace.set_panels_task(cx.spawn_in(window, async move |workspace, cx| {
                        let panel = TerminalPanel::load(workspace.clone(), cx.clone()).await?;
                        workspace.update_in(cx, |workspace, window, cx| {
                            workspace.add_panel(panel, window, cx);
                        })
                    }));
                }
            })
            .detach();
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/stay"), serde_json::json!({}))
            .await;
        fs.insert_tree(util::path!("/moving"), serde_json::json!({}))
            .await;
        let stay = Project::test(fs.clone(), [util::path!("/stay").as_ref()], cx).await;
        let moving = Project::test(fs, [util::path!("/moving").as_ref()], cx).await;
        let (source, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(stay, window, cx));
        let panel = source.update_in(cx, |multi, window, cx| {
            let workspace = multi.test_add_workspace(moving, window, cx);
            multi.open_sidebar(cx);
            workspace.update(cx, |workspace, cx| {
                let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            })
        });
        cx.run_until_parked();
        (source, panel, cx)
    }

    #[gpui::test]
    async fn window_transfer_saved_center_terminal_never_launches_during_preparation(
        cx: &mut TestAppContext,
    ) {
        use workspace::SerializableItem as _;
        let (source, _, cx) = project_with_terminal_panel(cx).await;
        let checked = std::rc::Rc::new(std::cell::Cell::new(false));
        let check = checked.clone();
        let _observer = cx.update(|_, cx| {
            cx.observe_new(move |workspace: &mut Workspace, window, cx| {
                if !workspace.persistence_suspended() {
                    return;
                }
                let check = check.clone();
                let project = workspace.project().clone();
                let panels = workspace.take_panels_task();
                let window = window.expect("preparing window");
                workspace.set_panels_task(cx.spawn_in(window, async move |owner, cx| {
                    let task = cx.update(|window, cx| {
                        TerminalView::deserialize(
                            project,
                            owner,
                            workspace::WorkspaceId::from_i64(123),
                            123,
                            window,
                            cx,
                        )
                    })?;
                    assert!(
                        task.is_ready(),
                        "a speculative restore must not schedule a shell"
                    );
                    assert!(task.await.is_err());
                    check.set(true);
                    if let Some(panels) = panels {
                        panels.await?;
                    }
                    Ok(())
                }));
            })
        });
        source
            .update_in(cx, |multi, window, cx| {
                let key = multi.workspace().read(cx).project_group_key(cx);
                multi.open_project_group_in_new_window(&key, window, cx)
            })
            .await
            .expect("normal live move");
        cx.run_until_parked();
        assert!(checked.get());
    }

    #[gpui::test]
    async fn window_transfer_blocks_late_launches_on_a_detached_panel(cx: &mut TestAppContext) {
        init_test(cx);
        let (window, panel) = init_workspace_with_panel(cx).await;
        let late = window
            .update(cx, |_, window, cx| {
                let terminal = display_terminal(cx);
                panel.update(cx, |panel, cx| {
                    panel.window_binding_changed(false, None, window, cx);
                    panel.spawn_pending_terminal(window, cx, async move |_, _| {
                        Ok(terminal.downgrade())
                    })
                })
            })
            .expect("original window");
        assert!(
            late.await.is_err(),
            "the old panel accepted another terminal"
        );
    }

    #[gpui::test]
    async fn window_transfer_validates_dormant_terminal_layouts_by_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
        let (window, panel) = init_workspace_with_panel(cx).await;
        let (id, key) = window
            .update(cx, |multi, _, cx| {
                multi.workspace().update(cx, |workspace, _| {
                    workspace.set_random_database_id();
                    (
                        workspace.database_id().expect("id"),
                        TerminalPanel::serialization_key(workspace).expect("key"),
                    )
                })
            })
            .expect("source");
        let db = cx.update(|cx| KeyValueStore::global(cx));
        let validate = |id, cx: &mut TestAppContext| {
            panel.read_with(cx, |panel, cx| panel.validate_window_restore(id, cx))
        };
        assert!(validate(id, cx).is_ok());
        for (value, allowed) in [
            (r#"{"items":[]}"#, true),
            (r#"{"items":[43]}"#, false),
            (r#"{"items":{"Pane":{"active":true,"children":[]}}}"#, true),
            (
                r#"{"items":{"Group":{"axis":"horizontal","children":[{"Pane":{"active":true,"children":[99]}}]}}}"#,
                false,
            ),
            ("invalid", false),
        ] {
            db.write_kvp(key.clone(), value.into())
                .await
                .expect("fixture");
            assert_eq!(validate(id, cx).is_ok(), allowed);
            assert!(validate(WorkspaceId::from_i64(i64::from(id) ^ 1), cx).is_ok());
            assert_eq!(
                db.read_kvp(&key).expect("saved layout").as_deref(),
                Some(value)
            );
        }
    }

    #[gpui::test]
    async fn move_project_keeps_collapsed_terminal_splits_and_sessions(cx: &mut TestAppContext) {
        let (source, panel, cx) = project_with_terminal_panel(cx).await;
        let source_window = cx.update(|window, _| window.window_handle());
        let key = source.read_with(cx, |multi, cx| {
            TerminalPanel::serialization_key(multi.workspace().read(cx)).expect("source key")
        });
        let original = panel.update_in(cx, |panel, window, cx| {
            let project = panel.project.upgrade().expect("project");
            let first = panel.active_pane.clone();
            let second = new_terminal_pane(panel.workspace.clone(), project, false, window, cx);
            panel.center.split(&first, &second, SplitDirection::Right);
            let first_view = add_display_tab(panel, &first, window, cx);
            let selected = add_display_tab(panel, &second, window, cx);
            let last = add_display_tab(panel, &second, window, cx);
            selected.update(cx, |view, cx| view.set_custom_title(Some("log".into()), cx));
            last.read(cx)
                .entity()
                .clone()
                .update(cx, |_, cx| cx.emit(terminal::Event::Bell));
            second.update(cx, |pane, cx| {
                pane.set_pinned_count(1);
                pane.activate_item(0, false, false, window, cx);
            });
            panel.active_pane = second;
            [first_view, selected, last]
        });
        cx.run_until_parked();
        assert!(!panel.read_with(cx, |panel, _| panel.active));
        source
            .update_in(cx, |multi, window, cx| {
                let key = multi.workspace().read(cx).project_group_key(cx);
                multi.open_project_group_in_new_window(&key, window, cx)
            })
            .await
            .expect("project move");
        cx.run_until_parked();
        let target = cx
            .windows()
            .into_iter()
            .find(|window| *window != source_window)
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .expect("destination");
        let moved = target
            .read_with(&*cx, |multi, cx| {
                multi
                    .workspace()
                    .read(cx)
                    .panel::<TerminalPanel>(cx)
                    .expect("terminal panel")
            })
            .expect("destination");
        moved.read_with(cx, |moved, cx| {
            assert!(!moved.active);
            assert!(moved.window_binding == WindowBinding::Attached);
            assert_eq!(moved.center.panes().len(), 2);
            assert_eq!(moved.active_pane, moved.center.last_pane());
            let active = moved.active_pane.read(cx);
            assert_eq!(active.pinned_count(), 1);
            assert_eq!(active.active_item_index(), 0);
            assert!(moved.button_status(cx).unread);
            let tabs = moved
                .panes()
                .into_iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                .collect::<Vec<_>>();
            assert_eq!(tabs.len(), original.len());
            for (tab, source) in tabs.iter().zip(&original) {
                assert_ne!(tab, source);
                assert_eq!(tab.read(cx).workspace, moved.workspace);
                assert_eq!(tab.read(cx).entity(), source.read(cx).entity());
                assert_eq!(tab.read(cx).custom_title(), source.read(cx).custom_title());
            }
        });
        for view in original {
            let terminal = view.read_with(cx, |view, _| view.entity().clone());
            terminal.update(cx, |terminal, _| {
                assert!(terminal.take_input_log().is_empty());
                assert!(terminal.take_pty_write_log().is_empty());
            });
        }
        panel.read_with(cx, |source, _| {
            assert!(source.window_binding == WindowBinding::Suspended);
            assert!(source.pending_serialization.is_ready());
        });
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let saved = cx
            .update(|_, cx| KeyValueStore::global(cx))
            .read_kvp(&key)
            .expect("read layout")
            .expect("saved layout");
        let expected = moved.update(cx, |moved, cx| {
            let layout = serialize_pane_group(&moved.center, &moved.active_pane, cx);
            serde_json::to_string(&SerializedTerminalPanel {
                items: SerializedItems::WithSplits(layout),
                active_item_id: None,
            })
            .expect("new layout")
        });
        assert_eq!(saved, expected);
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn move_project_preserves_a_live_pty_and_its_unsubmitted_input(cx: &mut TestAppContext) {
        const MARKER: &str = "luma-pending-line";
        async fn wait_for_pty(
            terminal: &Entity<Terminal>,
            cx: &mut TestAppContext,
            ready: impl Fn(&Terminal) -> bool,
        ) {
            for _ in 0..200 {
                if terminal.read_with(cx, |terminal, _| ready(terminal)) {
                    return;
                }
                cx.background_executor
                    .timer(Duration::from_millis(10))
                    .await;
            }
            panic!("dedicated PTY did not reach the expected state");
        }
        cx.executor().allow_parking();
        let (source, panel, cx) = project_with_terminal_panel(cx).await;
        let source_window = cx.update(|window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().project.shell =
                        Some(settings::Shell::Program("/bin/cat".into()));
                });
            });
            assert!(matches!(&TerminalSettings::get_global(cx).shell, Shell::Program(program) if program == "/bin/cat"));
            window.window_handle()
        });
        // No working directory means no directory environment shell or activation script.
        let terminal = panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("start cat on a PTY")
            .upgrade()
            .expect("live process");
        source.update_in(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.open_panel::<TerminalPanel>(window, cx);
            });
        });
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.active));
        let pid = terminal.update(cx, |terminal, _| {
            assert!(terminal.is_pty() && terminal.has_active_pty_resources());
            let pid = terminal.pid_getter().expect("PTY child").fallback_pid();
            assert_eq!(terminal.pid(), Some(pid));
            terminal.input(MARKER.as_bytes());
            pid
        });
        wait_for_pty(&terminal, cx, |terminal| {
            terminal.get_content().matches(MARKER).count() == 1
        })
        .await;
        source
            .update_in(cx, |multi, window, cx| {
                let key = multi.workspace().read(cx).project_group_key(cx);
                multi.open_project_group_in_new_window(&key, window, cx)
            })
            .await
            .expect("project move");
        cx.run_until_parked();
        let moved = cx
            .windows()
            .into_iter()
            .find(|window| *window != source_window)
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .expect("destination")
            .read_with(&*cx, |multi, cx| {
                let panel = multi
                    .workspace()
                    .read(cx)
                    .panel::<TerminalPanel>(cx)
                    .expect("panel");
                assert!(panel.read(cx).active);
                let item = panel
                    .read(cx)
                    .active_pane
                    .read(cx)
                    .active_item()
                    .expect("active terminal");
                item.downcast::<TerminalView>()
                    .expect("terminal view")
                    .read(cx)
                    .entity()
                    .clone()
            })
            .expect("destination");
        assert_eq!(terminal, moved);
        moved.update(cx, |terminal, _| {
            assert_eq!(terminal.pid(), Some(pid));
            assert_eq!(
                terminal.pid_getter().expect("PTY child").fallback_pid(),
                pid
            );
            assert_eq!(terminal.get_content().matches(MARKER).count(), 1);
            assert_eq!(
                terminal.take_pty_write_log(),
                vec![MARKER.as_bytes().to_vec()]
            );
            terminal.input(b"\r".as_slice());
        });
        // The line discipline echoed the input once. The second copy only
        // arrives after cat receives the original line when Enter is pressed.
        wait_for_pty(&moved, cx, |terminal| {
            terminal.get_content().matches(MARKER).count() == 2
        })
        .await;
        let closed = Rc::new(Cell::new(false));
        let _closed = cx.update(|_, cx| {
            let closed = closed.clone();
            cx.subscribe(&moved, move |_, event, _| {
                if matches!(event, terminal::Event::CloseTerminal) {
                    closed.set(true);
                }
            })
        });
        moved.update(cx, |terminal, _| terminal.input(b"\x04".as_slice()));
        wait_for_pty(&moved, cx, |_| closed.get()).await;
        moved.update(cx, |terminal, _| {
            terminal.release_pty_resources();
            assert!(!terminal.has_active_pty_resources());
        });
    }

    #[gpui::test]
    async fn move_project_rejects_an_unfinished_center_terminal(cx: &mut TestAppContext) {
        let (source, panel, cx) = project_with_terminal_panel(cx).await;
        let original = source.read_with(cx, |multi, _| multi.workspace().clone());
        let (release, wait) = oneshot::channel();
        let launch = original.update_in(cx, |workspace, window, cx| {
            TerminalPanel::add_center_terminal(workspace, window, cx, move |_, cx| {
                let terminal = display_terminal(cx);
                cx.spawn(async move |_, _| {
                    wait.await?;
                    Ok(terminal)
                })
            })
        });
        cx.run_until_parked();
        assert!(
            panel.read_with(cx, |panel, cx| panel.has_no_terminals(cx)),
            "a center request must not suppress a dock's default terminal"
        );
        let result = source
            .update_in(cx, |multi, window, cx| {
                let key = original.read(cx).project_group_key(cx);
                multi.open_project_group_in_new_window(&key, window, cx)
            })
            .await;
        assert!(
            result.is_err(),
            "pending launch would return to a detached workspace"
        );
        assert_eq!(cx.windows().len(), 1);
        release.send(()).expect("release launch");
        let terminal = launch.await.expect("display terminal");
        cx.run_until_parked();
        original.read_with(cx, |workspace, cx| {
            let view = workspace
                .active_item_as::<TerminalView>(cx)
                .expect("source tab");
            assert_eq!(view.read(cx).entity().downgrade(), terminal);
            assert_eq!(
                workspace
                    .panel::<TerminalPanel>(cx)
                    .expect("panel")
                    .read(cx)
                    .pending_terminals_to_add,
                0
            );
        });
    }

    #[gpui::test]
    async fn move_project_rejects_a_busy_terminal_panel_without_releasing_it(
        cx: &mut TestAppContext,
    ) {
        let (source, panel, cx) = project_with_terminal_panel(cx).await;
        let original = source.read_with(cx, |multi, _| multi.workspace().clone());
        let view = panel.update_in(cx, |panel, window, cx| {
            add_display_tab(panel, &panel.active_pane, window, cx)
        });
        for state in ["restoring", "pending", "deferred", "renaming"] {
            panel.update_in(cx, |panel, window, cx| {
                panel.restoring = state == "restoring";
                panel.pending_terminals_to_add = usize::from(state == "pending");
                panel.deferred_tasks.clear();
                if state == "deferred" {
                    panel.deferred_tasks.insert(
                        TaskId("waiting".into()),
                        cx.spawn(async |_, _| futures::future::pending().await),
                    );
                }
                if state == "renaming" {
                    view.update(cx, |view, cx| {
                        view.rename_terminal(&crate::RenameTerminal, window, cx)
                    });
                }
            });
            let result = source
                .update_in(cx, |multi, window, cx| {
                    let key = original.read(cx).project_group_key(cx);
                    multi.open_project_group_in_new_window(&key, window, cx)
                })
                .await;
            assert!(result.is_err(), "moved while {state}");
            cx.run_until_parked();
            assert_eq!(cx.windows().len(), 1);
            source.read_with(cx, |multi, cx| {
                assert_eq!(multi.workspace(), &original);
                assert_eq!(
                    original.read(cx).panel::<TerminalPanel>(cx),
                    Some(panel.clone())
                );
                assert_eq!(
                    panel
                        .read(cx)
                        .active_pane
                        .read(cx)
                        .items_of_type::<TerminalView>()
                        .next(),
                    Some(view.clone())
                );
            });
        }
    }

    fn observe_collapsed_panel(
        panel: &Entity<TerminalPanel>,
        cx: &mut VisualTestContext,
    ) -> Rc<Cell<Option<PanelStatus>>> {
        let observed = Rc::new(Cell::new(None));
        cx.update(|_, cx| {
            let observed = observed.clone();
            cx.observe(panel, move |panel, cx| {
                let panel = panel.read(cx);
                assert!(!panel.active);
                observed.set(Some(panel.button_status(cx)));
            })
            .detach();
        });
        observed
    }

    #[test]
    fn terminal_panel_task_status_is_independent_of_tab_order() {
        let mut statuses = Vec::new();
        for (task, expected) in [
            (
                TaskStatus::Completed { success: true },
                PanelActivity::Completed,
            ),
            (TaskStatus::Unknown, PanelActivity::Unknown),
            (
                TaskStatus::Completed { success: false },
                PanelActivity::Failed,
            ),
            (TaskStatus::Running, PanelActivity::Running),
        ] {
            statuses.push(task);
            let tasks = statuses.iter().copied();
            assert_eq!(
                tasks.clone().fold(PanelActivity::Idle, include_task_status),
                expected
            );
            assert_eq!(
                tasks.rev().fold(PanelActivity::Idle, include_task_status),
                expected
            );
        }
    }

    #[gpui::test]
    async fn collapsed_panel_status_tracks_bells_and_all_split_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let (window, panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let (split, view) = panel.update_in(cx, |panel, window, cx| {
            let project = panel.project.upgrade().expect("workspace project");
            let split = new_terminal_pane(panel.workspace.clone(), project, false, window, cx);
            panel
                .center
                .split(&panel.active_pane, &split, SplitDirection::Right);
            add_display_tab(panel, &panel.active_pane, window, cx);
            let view = add_display_tab(panel, &split, window, cx);
            add_display_tab(panel, &split, window, cx);
            (split, view)
        });
        cx.run_until_parked();
        let status =
            |cx: &VisualTestContext| panel.read_with(cx, |panel, cx| panel.button_status(cx));
        assert_eq!(status(cx), PanelStatus::default());
        let observed = observe_collapsed_panel(&panel, cx);
        let terminal = view.read_with(cx, |view, _| view.terminal().clone());
        terminal.update(cx, |_, cx| cx.emit(terminal::Event::Bell));
        let unread = PanelStatus {
            unread: true,
            ..Default::default()
        };
        assert_eq!(status(cx), unread);
        assert_eq!(observed.take(), Some(unread));
        terminal.update(cx, |_, cx| cx.emit(terminal::Event::Bell));
        assert_eq!(observed.take(), None);

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().show_count_badge = Some(true);
                });
            });
        });
        split.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, false, window, cx);
        });
        let counted = PanelStatus {
            count: Some(PanelCount::Terminals(3)),
            ..unread
        };
        assert_eq!(status(cx), counted);
        assert_eq!(observed.take(), Some(counted));
        view.update(cx, TerminalView::clear_bell);
        assert_eq!(
            observed.take(),
            Some(PanelStatus {
                unread: false,
                ..counted
            })
        );
        view.update(cx, TerminalView::clear_bell);
        assert_eq!(observed.take(), None);

        terminal.update(cx, |_, cx| cx.emit(terminal::Event::Bell));
        split.update_in(cx, |pane, window, cx| {
            pane.remove_item(view.entity_id(), false, true, window, cx);
        });
        assert_eq!(
            status(cx),
            PanelStatus {
                count: Some(PanelCount::Terminals(2)),
                ..Default::default()
            }
        );
        assert_eq!(observed.take(), Some(status(cx)));
    }

    #[cfg(unix)]
    async fn replace_with_test_task(
        view: &Entity<TerminalView>,
        label: &str,
        program: &str,
        cx: &mut VisualTestContext,
    ) -> (Entity<Terminal>, Task<Option<ExitStatus>>) {
        let builder = cx
            .update(|_, cx| {
                terminal::TerminalBuilder::new(
                    None,
                    terminal::TerminalMode::task(SpawnInTerminal {
                        label: label.into(),
                        full_label: label.into(),
                        hide: task::HideStrategy::Never,
                        show_summary: false,
                        show_command: false,
                        ..Default::default()
                    }),
                    Shell::Program(program.to_owned()),
                    HashMap::default(),
                    terminal::terminal_settings::CursorShape::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    vec![],
                    Duration::ZERO,
                    false,
                    0,
                    cx,
                    vec![],
                    util::paths::PathStyle::local(),
                )
            })
            .await
            .expect("headless task");
        view.update_in(cx, |view, window, cx| {
            let terminal = cx.new(|cx| builder.subscribe(cx));
            let completion = terminal.read(cx).wait_for_completed_task(cx);
            view.set_terminal(terminal.clone(), window, cx);
            (terminal, completion)
        })
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_panel_reusing_a_terminal_follows_the_moved_view(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window, terminals) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.update(|_, cx| cx.set_global(terminal::HeadlessTerminal(true)));
        let task = SpawnInTerminal {
            id: TaskId("test-run-reuse".into()),
            label: "Build".into(),
            full_label: "Build".into(),
            allow_concurrent_runs: true,
            use_new_terminal: false,
            reveal: RevealStrategy::Always,
            ..echo_task()
        };
        let original = terminals
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_task(task.clone(), RevealStrategy::Never, window, cx)
            })
            .await
            .expect("original console");
        original
            .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
            .expect("live terminal")
            .await
            .expect("original exit");
        let (pane, first, second) = terminals.update_in(cx, |panel, window, cx| {
            let pane = panel.active_pane.clone();
            let first = pane
                .read(cx)
                .items_of_type::<TerminalView>()
                .next()
                .expect("task tab");
            let second = add_display_tab(panel, &pane, window, cx);
            (pane, first, second)
        });
        let replacing =
            terminals.update_in(cx, |panel, window, cx| panel.spawn_task(&task, window, cx));
        pane.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(second.clone()), false, false, Some(0), window, cx);
            assert_eq!(pane.index_for_item(&first), Some(1));
        });
        let replacement = replacing.await.expect("replacement");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(first.read(cx).terminal().downgrade(), replacement);
            assert!(first.focus_handle(cx).contains_focused(window, cx));
            assert!(!second.focus_handle(cx).contains_focused(window, cx));
            assert_eq!(pane.read(cx).items_len(), 2);
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_panel_exposes_silent_exit_and_keeps_the_original_tab_in_place(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window, terminals) = init_workspace_with_panel(cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        cx.update(|_, cx| {
            cx.set_global(terminal::HeadlessTerminal(true));
            cx.bind_keys([
                gpui::KeyBinding::new("alt-4", ShowRun, None),
                gpui::KeyBinding::new("home", menu::SelectFirst, None),
                gpui::KeyBinding::new("end", menu::SelectLast, None),
                gpui::KeyBinding::new("ctrl-f2", StopSelectedRun, Some("RunPanel")),
                gpui::KeyBinding::new("ctrl-f5", RestartSelectedRun, Some("RunPanel")),
            ]);
        });
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            add_run_panel(workspace, zed_actions::Spawn::modal(), window, cx);
            workspace.panel::<RunPanel>(cx).expect("run panel")
        });
        let (first, second) = terminals.update_in(cx, |panel, window, cx| {
            (
                add_display_tab(panel, &panel.active_pane, window, cx),
                add_display_tab(panel, &panel.active_pane, window, cx),
            )
        });
        let (failed, completion) = replace_with_test_task(&first, "same", "false", cx).await;
        let failure = completion
            .await
            .expect("exit")
            .code()
            .expect("verified exit code");
        let (success, completion) = replace_with_test_task(&second, "same", "true", cx).await;
        assert!(completion.await.expect("exit").success());
        cx.simulate_resize(gpui::size(px(480.), px(500.)));
        cx.simulate_keystrokes("alt-4 home");
        cx.run_until_parked();
        let selected = |cx: &mut VisualTestContext| {
            panel
                .read_with(cx, |panel, cx| panel.selected_run_for_test(cx))
                .expect("selected console")
        };
        assert_eq!(selected(cx).exit_code, Some(0));
        assert_eq!(
            selected(cx).pid,
            success.read_with(cx, |terminal, _| terminal.task_pid())
        );
        let info = cx
            .debug_bounds("run-console-info")
            .expect("selected run summary");
        let output = cx
            .debug_bounds("run-console-output")
            .expect("console output");
        let row = cx.debug_bounds("run-output-1").expect("second row");
        assert!(row.bottom() <= info.top() && info.bottom() <= output.top());
        assert!(output.size.height > px(16.));
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let selected = selected(cx);
        assert_eq!(selected.exit_code, Some(failure));
        assert_eq!(
            selected.pid,
            failed.read_with(cx, |terminal, _| terminal.task_pid())
        );
        assert!(
            !selected.can_restart && !selected.can_stop,
            "untracked console"
        );
        cx.simulate_keystrokes("ctrl-f2 ctrl-f5");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(panel.focus_handle(cx).contains_focused(window, cx));
            assert!(workspace.read(cx).is_panel_visible(panel.entity_id(), cx));
            assert_eq!(terminals.read(cx).active_pane.read(cx).items_len(), 2);
            assert_eq!(first.read(cx).terminal(), &failed);
            assert_eq!(second.read(cx).terminal(), &success);
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_panel_selects_real_output_and_rejects_stale_tabs(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window, terminals) = init_workspace_with_panel(cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        cx.update(|_, cx| {
            cx.set_global(terminal::HeadlessTerminal(true));
            cx.bind_keys([
                gpui::KeyBinding::new("alt-4", ShowRun, None),
                gpui::KeyBinding::new("up", menu::SelectPrevious, None),
                gpui::KeyBinding::new("down", menu::SelectNext, None),
                gpui::KeyBinding::new("home", menu::SelectFirst, None),
                gpui::KeyBinding::new("end", menu::SelectLast, None),
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("tab", menu::SelectNext, None),
                gpui::KeyBinding::new("shift-tab", menu::SelectPrevious, None),
            ]);
        });
        let (panel, center) = workspace.update_in(cx, |workspace, window, cx| {
            add_run_panel(workspace, zed_actions::Spawn::modal(), window, cx);
            (
                workspace.panel::<RunPanel>(cx).expect("run panel"),
                workspace.active_pane().clone(),
            )
        });
        let dock = terminals.read_with(cx, |panel, _| panel.active_pane.clone());
        let (docked, centered, other) = terminals.update_in(cx, |panel, window, cx| {
            let docked = add_display_tab(panel, &dock, window, cx);
            let other = add_display_tab(panel, &dock, window, cx);
            let centered = add_display_tab(panel, &center, window, cx);
            add_display_tab(panel, &center, window, cx);
            (docked, centered, other)
        });
        cx.run_until_parked();
        let activity = |cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, cx| panel.button_status(cx).activity)
        };
        assert_eq!(activity(cx), PanelActivity::Idle);
        let (_, failed) = replace_with_test_task(&docked, "check", "false", cx).await;
        assert_eq!(activity(cx), PanelActivity::Running);
        assert!(!failed.await.expect("failed task").success());
        assert_eq!(activity(cx), PanelActivity::Failed);
        let (original, finished) = replace_with_test_task(&centered, "check", "true", cx).await;
        assert_eq!(activity(cx), PanelActivity::Running);
        assert!(finished.await.expect("successful task").success());
        assert_eq!(activity(cx), PanelActivity::Failed);
        cx.simulate_keystrokes("alt-4");
        cx.run_until_parked();
        cx.simulate_keystrokes("home");
        cx.update(|window, cx| {
            assert!(panel.focus_handle(cx).is_focused(window), "run list focus");
            assert_eq!(
                panel.read(cx).selected_view_id(),
                Some(centered.entity_id()),
                "newest console selected"
            );
            let tree = window.debug_a11y_tree_json().expect("accessible task list");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
            let entries = tree["nodes"]
                .as_object()
                .expect("nodes")
                .values()
                .filter(|node| {
                    node["aria"]["role"] == "ListBoxOption" && node["aria"]["label"] == "check"
                })
                .collect::<Vec<_>>();
            assert_eq!(entries.len(), 2, "plain shells are excluded");
            for (source, status) in [
                (ui::t("Terminal Panel"), ui::t("Failed")),
                (ui::t("Editor"), ui::t("Completed")),
            ] {
                let detail = format!("{source} · {status}");
                assert!(
                    entries
                        .iter()
                        .any(|entry| entry["aria"]["description"] == detail)
                );
            }
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(
                center.read(cx).active_item().map(|item| item.item_id()),
                Some(centered.entity_id())
            );
            assert!(centered.focus_handle(cx).contains_focused(window, cx));
            assert_eq!(centered.read(cx).terminal(), &original);
            assert_eq!(center.read(cx).items_len(), 2);
        });
        cx.simulate_keystrokes("alt-4");
        cx.run_until_parked();
        cx.simulate_keystrokes("home down");
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.selected_view_id()),
            Some(docked.entity_id())
        );
        dock.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(other), false, false, Some(0), window, cx);
            assert_eq!(pane.index_for_item(&docked), Some(1));
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                workspace
                    .read(cx)
                    .is_panel_visible(terminals.entity_id(), cx)
            );
            assert!(docked.focus_handle(cx).contains_focused(window, cx));
            assert_eq!(dock.read(cx).items_len(), 2);
        });
        cx.simulate_keystrokes("alt-4");
        cx.run_until_parked();
        cx.simulate_keystrokes("home");
        cx.update(|window, cx| {
            assert!(
                panel.focus_handle(cx).is_focused(window),
                "return from terminal to run list"
            );
            assert!(!docked.focus_handle(cx).contains_focused(window, cx));
        });
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| {
            let focus = panel.focus_handle(cx);
            assert!(focus.contains_focused(window, cx) && !focus.is_focused(window));
        });
        cx.simulate_keystrokes("shift-tab");
        cx.update(|window, cx| assert!(panel.focus_handle(cx).is_focused(window)));
        let row = cx.debug_bounds("run-output-0").expect("center row");
        let info = cx.debug_bounds("run-console-info").expect("run summary");
        let output = cx
            .debug_bounds("run-console-output")
            .expect("console output");
        assert!(row.right() <= info.left() && row.right() <= output.left());
        assert!(info.bottom() <= output.top() && output.size.height > px(16.));
        let first = row.center();
        cx.simulate_mouse_down(first, gpui::MouseButton::Left, gpui::Modifiers::none());
        let (replacement, finished) = replace_with_test_task(&centered, "check", "true", cx).await;
        assert_ne!(original, replacement);
        assert!(finished.await.expect("replacement").success());
        cx.run_until_parked();
        cx.simulate_mouse_up(first, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                panel.focus_handle(cx).contains_focused(window, cx),
                "no automatic retarget"
            );
        });
        cx.simulate_keystrokes("end");
        dock.update_in(cx, |pane, window, cx| {
            pane.remove_item(docked.entity_id(), false, true, window, cx);
        });
        let removed = docked.downgrade();
        drop(docked);
        cx.run_until_parked();
        assert!(
            removed.upgrade().is_none(),
            "run panel must release closed tabs"
        );
        assert_eq!(activity(cx), PanelActivity::Completed);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(panel.focus_handle(cx).contains_focused(window, cx));
        });
        let current = cx.debug_bounds("run-output-0").expect("remaining row");
        cx.simulate_click(current.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(panel.focus_handle(cx).is_focused(window));
            assert_eq!(
                panel.read(cx).selected_view_id(),
                Some(centered.entity_id())
            );
            assert!(workspace.read(cx).is_panel_visible(panel.entity_id(), cx));
            assert_eq!(centered.read(cx).terminal(), &replacement);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(centered.focus_handle(cx).contains_focused(window, cx));
            assert_eq!(centered.read(cx).terminal(), &replacement);
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn collapsed_panel_status_tracks_silent_task_exit_and_reuse(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window, panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let view = panel.update_in(cx, |panel, window, cx| {
            add_display_tab(panel, &panel.active_pane, window, cx)
        });
        cx.run_until_parked();
        cx.update(|_, cx| cx.set_global(terminal::HeadlessTerminal(true)));
        let observed = observe_collapsed_panel(&panel, cx);
        for (program, expected) in [
            ("false", PanelActivity::Failed),
            ("true", PanelActivity::Completed),
        ] {
            let (terminal, completion) = replace_with_test_task(&view, "", program, cx).await;
            let running = PanelStatus {
                activity: PanelActivity::Running,
                ..Default::default()
            };
            assert_eq!(observed.take(), Some(running));
            terminal.update(cx, |_, cx| cx.emit(terminal::Event::Bell));
            assert_eq!(
                observed.take(),
                Some(PanelStatus {
                    unread: true,
                    ..running
                })
            );
            let exit = completion.await.expect("task exit");
            assert_eq!(exit.success(), expected == PanelActivity::Completed);
            assert_eq!(
                observed.take(),
                Some(PanelStatus {
                    activity: expected,
                    unread: true,
                    count: None,
                })
            );
        }
    }

    #[gpui::test]
    async fn automatic_shell_does_not_reopen_a_closed_agent_tool(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let (window, terminal) = init_workspace_with_panel(cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| workspace::dock::test::TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
            workspace.set_agent_mode(true, window, cx);
            terminal.update(cx, |panel, _| panel.restoring = true);
            workspace.focus_panel::<TerminalPanel>(window, cx);
            assert!(workspace.agent_panel_tab_active(TerminalPanel::persistent_name(), cx));
        });
        let shell = terminal
            .update_in(cx, |panel, window, cx| {
                panel.finish_restoration(false, window, cx)
            })
            .expect("empty visible terminal starts a shell");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<TerminalPanel>(window, cx)
        });
        shell.await.expect("shell completed in background");
        cx.run_until_parked();
        assert!(!workspace.read_with(cx, |workspace, cx| {
            workspace.agent_panel_tab_active(TerminalPanel::persistent_name(), cx)
        }));
        assert_eq!(
            terminal.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len()),
            1
        );
    }

    #[gpui::test]
    async fn test_panel_terminals_emit_workspace_item_events(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("Failed to read workspace");

        let added_items = Rc::new(RefCell::new(Vec::new()));
        let removed_items = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let added_items = added_items.clone();
            let removed_items = removed_items.clone();
            cx.subscribe(
                &workspace,
                move |_, event: &workspace::Event, _| match event {
                    workspace::Event::ItemAdded { item } => {
                        added_items.borrow_mut().push(item.item_id())
                    }
                    workspace::Event::ItemRemoved { item_id } => {
                        removed_items.borrow_mut().push(*item_id)
                    }
                    _ => {}
                },
            )
        });

        for _ in 0..2 {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .expect("Failed to update workspace")
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();

        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane.clone());
        let item_ids = pane.read_with(cx, |pane, _| {
            pane.items().map(|item| item.item_id()).collect::<Vec<_>>()
        });
        assert_eq!(item_ids.len(), 2);
        assert_eq!(*added_items.borrow(), item_ids);

        window_handle
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(item_ids[0], SaveIntent::Skip, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to close panel terminal");
        cx.run_until_parked();

        assert_eq!(*removed_items.borrow(), vec![item_ids[0]]);
    }

    #[gpui::test]
    async fn test_terminal_panel_starts_open_follows_setting(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        !terminal_panel.starts_open(window, cx),
                        "terminal panel should not start open by default"
                    );
                });
            })
            .expect("Failed to read terminal panel starts_open default");

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().starts_open = Some(true);
            });
        });

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel.starts_open(window, cx),
                        "terminal panel should start open when configured"
                    );
                });
            })
            .expect("Failed to read configured terminal panel starts_open");
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_by_default(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");

        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "Terminal should be added to the panel when no center terminal is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        assert_eq!(center_items_before, 1, "Center pane should have 1 terminal");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should be added to the panel when panel is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_local_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal { local: true },
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal with local=true");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New local terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused_and_center_has_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane.read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should go to panel when panel is focused, even if center has a terminal"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal when panel is focused"
        );
    }

    fn set_max_tabs(cx: &mut TestAppContext, value: Option<usize>) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.max_tabs = value.map(|v| NonZero::new(v).unwrap())
            });
        });
    }

    pub fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }
}
