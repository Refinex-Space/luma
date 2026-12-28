use crate::{DebugPanel, NewProcessModal, NewProcessMode, debugger_panel::DebugTarget};
use anyhow::{Context as _, Result, ensure};
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{AppContext as _, DismissEvent, Entity, EntityId, Task, WeakEntity, actions};
use picker::{Picker, PickerDelegate};
use project::{
    ProjectPath, TaskContexts, TaskSourceKind, WorktreeId, task_inventory::Inventory,
    trusted_worktrees::TrustedWorktrees,
};
use std::{path::PathBuf, sync::Arc};
use task::{DebugScenario, ResolvedTask, TaskId};
use ui::{ButtonLike, ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

actions!(
    debugger,
    [
        /// Chooses a task or debug configuration without launching it.
        SelectRunConfiguration,
        /// Executes the selected configuration, or chooses a task for the current editor.
        RunSelectedConfiguration,
        /// Follows the current editor when choosing what to run.
        ClearRunConfiguration,
    ]
);

#[derive(PartialEq, Eq, Clone)]
enum Identity {
    Task(TaskId, Option<PathBuf>),
    Debug(Arc<DebugScenario>, Option<ProjectPath>),
}

#[derive(PartialEq, Eq, Clone)]
struct Pin {
    tree: WorktreeId,
    source: TaskSourceKind,
    identity: Identity,
    title: SharedString,
}

impl Pin {
    fn debug(&self) -> bool {
        matches!(self.identity, Identity::Debug(..))
    }

    fn detail(&self) -> SharedString {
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
            } => directory_in_worktree.as_unix_str().to_owned(),
            TaskSourceKind::Language { name } => name.to_string(),
            TaskSourceKind::Lsp { language_name, .. } => format!("LSP · {language_name}"),
            TaskSourceKind::UserInput => ui::t("Terminal").to_owned(),
        };
        format!("{mode} · {source}").into()
    }
}

struct Candidate {
    pin: Pin,
    task: Option<ResolvedTask>,
}

struct Catalog {
    inventory: Entity<Inventory>,
    revision: u64,
    active: Option<EntityId>,
    path: Option<ProjectPath>,
    tree: WorktreeId,
    contexts: TaskContexts,
    targets: Vec<Candidate>,
}

fn current_workspace(workspace: &Workspace, owner: &WeakEntity<Workspace>, cx: &App) -> bool {
    workspace.multi_workspace().is_none_or(|multi| {
        multi
            .upgrade()
            .is_some_and(|multi| multi.read(cx).workspace().downgrade() == *owner)
    })
}

fn allowed(workspace: &Workspace, tree: WorktreeId, cx: &mut App) -> bool {
    let project = workspace.project().read(cx);
    let store = project.worktree_store();
    project.is_local()
        && !project.is_shared()
        && !project.is_read_only(cx)
        && project.worktree_for_id(tree, cx).is_some_and(|handle| {
            let root = handle.read(cx);
            root.is_visible() && root.is_local() && !root.is_single_file()
        })
        && TrustedWorktrees::try_get_global(cx)
            .is_some_and(|trust| trust.update(cx, |trust, cx| trust.can_trust(&store, tree, cx)))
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
        .filter(|candidate| candidate.pin == *expected);
    let candidate = matches.next()?;
    matches.next().is_none().then_some(candidate)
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
                current_workspace(workspace, &owner, cx) && allowed(workspace, tree, cx),
                "Restricted project"
            );
            let inventory = inventory(workspace, cx).context("No task inventory")?;
            let revision = inventory.read(cx).configuration_revision();
            let active = workspace.active_item(cx).map(|item| item.item_id());
            Ok((
                inventory,
                revision,
                active,
                path,
                tree,
                tasks_ui::task_contexts(workspace, window, cx),
            ))
        });
        window.spawn(cx, async move |cx| {
            let (inventory, revision, active, path, tree, request) = initial??;
            let contexts = request.await;
            ensure!(contexts.worktree() == Some(tree), "Task context changed");
            let (templates, servers) = owner.update(cx, |workspace, cx| {
                ensure!(
                    allowed(workspace, tree, cx)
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
                    // A project-wide configuration should not change identity merely
                    // because the cursor moved between two unrelated methods.
                    let task = if matches!(
                        source,
                        TaskSourceKind::Worktree { .. } | TaskSourceKind::AbsPath { .. }
                    ) {
                        contexts
                            .task_context_for_worktree_id(tree)
                            .and_then(|context| {
                                template.resolve_task(&source.to_id_base(), context)
                            })
                    } else {
                        None
                    };
                    let task = task.or_else(|| contexts.resolve_task(&source, &template))?;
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
            let mut targets: Vec<_> = servers
                .into_iter()
                .chain(tasks)
                .map(|(source, task)| Candidate {
                    pin: Pin {
                        title: task.display_label().to_owned().into(),
                        identity: Identity::Task(task.id.clone(), task.resolved.cwd.clone()),
                        tree,
                        source,
                    },
                    task: Some(task),
                })
                .collect();
            targets.extend(scenarios.into_iter().map(|(source, scenario)| Candidate {
                pin: Pin {
                    title: scenario.label.clone(),
                    identity: Identity::Debug(Arc::new(scenario), path.clone()),
                    tree,
                    source,
                },
                task: None,
            }));
            Ok(Self {
                inventory,
                revision,
                tree,
                path,
                active,
                contexts,
                targets,
            })
        })
    }

    fn current(&self, workspace: &Workspace, owner: &WeakEntity<Workspace>, cx: &mut App) -> bool {
        current_workspace(workspace, owner, cx)
            && self.active == workspace.active_item(cx).map(|item| item.item_id())
            && self.path == workspace.active_project_path(cx)
            && inventory(workspace, cx).as_ref() == Some(&self.inventory)
            && self.revision == self.inventory.read(cx).configuration_revision()
            && self.contexts.file(cx).is_none_or(|file| !file.is_private())
            && allowed(workspace, self.tree, cx)
    }
}

struct Selector {
    toolbar: WeakEntity<RunToolbar>,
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
        let pin = hit
            .candidate_id
            .checked_sub(1)
            .and_then(|index| self.entries.get(index))
            .cloned();
        self.toolbar
            .update(cx, |bar, cx| bar.select(pin, cx))
            .log_err();
        cx.emit(DismissEvent);
    }
    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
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
                if pin.debug() {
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
            cx.observe(&workspace_handle, |_, _, cx| cx.notify())
                .detach();
            cx.observe(panel, |_, _, cx| cx.notify()).detach();
            Self {
                workspace: owner,
                debugger,
                selected: None,
                pending: None,
            }
        });
        let handle = toolbar.downgrade();
        workspace.register_action(move |_, _: &SelectRunConfiguration, window, cx| {
            handle
                .update(cx, |bar, cx| bar.resolve(None, window, cx))
                .log_err();
        });
        let handle = toolbar.downgrade();
        workspace.register_action(move |_, _: &RunSelectedConfiguration, window, cx| {
            let handle = handle.clone();
            window.defer(cx, move |window, cx| {
                handle.update(cx, |bar, cx| bar.start(window, cx)).log_err();
            });
        });
        let handle = toolbar.downgrade();
        workspace.register_action(move |_, _: &ClearRunConfiguration, _, cx| {
            handle.update(cx, |bar, cx| bar.select(None, cx)).log_err();
        });
        toolbar
    }

    fn select(&mut self, pin: Option<Pin>, cx: &mut Context<Self>) {
        self.pending = None;
        self.selected = pin;
        cx.notify();
    }

    fn resolve(&mut self, selected: Option<Pin>, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let owner = self.workspace.clone();
        let handle = cx.weak_entity();
        self.pending = Some(cx.spawn_in(window, async move |toolbar, cx| {
            let Ok(request) = cx.update(|window, cx| Catalog::load(owner.clone(), window, cx))
            else {
                return;
            };
            let catalog = request.await;
            toolbar
                .update(cx, |toolbar, cx| {
                    toolbar.pending = None;
                    cx.notify();
                })
                .log_err();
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
                        match (&pin.identity, target.task) {
                            (Identity::Task(..), Some(task)) => workspace
                                .schedule_resolved_task(pin.source, task, false, window, cx),
                            (Identity::Debug(scenario, _), None) => {
                                let Some(context) = catalog.contexts.active_context() else {
                                    Self::unavailable(workspace, cx);
                                    return;
                                };
                                let buffer = catalog
                                    .contexts
                                    .location()
                                    .map(|location| location.buffer.clone());
                                workspace.start_debug_session(
                                    scenario.as_ref().clone(),
                                    context.clone().into(),
                                    buffer,
                                    Some(pin.tree),
                                    window,
                                    cx,
                                );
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

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pin) = self.selected.clone() {
            self.resolve(Some(pin), window, cx);
        } else {
            self.open(NewProcessMode::Task, window, cx);
        }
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
    fn stop(&self, id: u64, restart: Option<Pin>, cx: &mut Context<Self>) {
        let handle = cx.weak_entity();
        self.workspace
            .update(cx, |workspace, cx| {
                if !current_workspace(workspace, &self.workspace, cx) {
                    return;
                }
                let stopped = if let Some(target) = restart {
                    workspace.stop_running_task_then(id, cx, move |_, window, cx| {
                        window.defer(cx, move |window, cx| {
                            handle
                                .update(cx, |bar, cx| {
                                    if bar.selected.as_ref() == Some(&target)
                                        && bar.pending.is_none()
                                    {
                                        bar.start(window, cx);
                                    }
                                })
                                .log_err();
                        });
                    })
                } else {
                    workspace.stop_running_task(id, cx)
                };
                if !stopped {
                    Self::unavailable(workspace, cx);
                }
            })
            .log_err();
    }
}

fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    icon: IconName,
    color: Color,
    disabled: Option<&'static str>,
) -> IconButton {
    let label = label.into();
    IconButton::toolbar(id, icon, label.clone())
        .icon_color(color)
        .when_some(disabled, |button, reason| {
            button
                .disabled(true)
                .aria_description(reason)
                .tooltip(move |_, cx| Tooltip::with_meta(label.clone(), None, reason, cx))
        })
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
        let session = self
            .debugger
            .upgrade()
            .and_then(|panel| panel.read(cx).active_session())
            .filter(|session| !session.read(cx).session(cx).read(cx).is_terminated());
        let pinned_debug = self.selected.as_ref().is_some_and(Pin::debug);
        let selected_task = self.selected.as_ref().and_then(|pin| match &pin.identity {
            Identity::Task(task, _) => Some(task),
            _ => None,
        });
        let busy = self
            .pending
            .is_some()
            .then(|| ui::t("Loading run configurations"));
        let label = self
            .selected
            .as_ref()
            .map(|pin| pin.title.clone())
            .unwrap_or_else(|| ui::t("Current File").into());
        let running_selected = running
            .as_ref()
            .is_some_and(|run| selected_task == Some(&run.id));

        let mut actions = Vec::new();
        if !pinned_debug && !running_selected {
            actions.push(
                button(
                    "launch-configuration",
                    ui::t("Run"),
                    IconName::PlayFilled,
                    Color::Success,
                    busy,
                )
                .when_some(
                    ui::KeyBinding::for_action(&RunSelectedConfiguration, cx)
                        .keyboard_shortcut_text(window, cx),
                    |button, shortcut| button.aria_keyshortcuts(shortcut),
                )
                .on_click(cx.listener(|bar, _, window, cx| bar.start(window, cx))),
            );
        }
        if session.is_none() {
            actions.push(
                button(
                    "debug-configuration",
                    if pinned_debug {
                        ui::t("Debug")
                    } else {
                        ui::t("Choose Debug Configuration")
                    },
                    IconName::Debug,
                    Color::Success,
                    busy,
                )
                .on_click(cx.listener(move |bar, _, window, cx| {
                    if pinned_debug {
                        bar.start(window, cx)
                    } else {
                        bar.open(NewProcessMode::Debug, window, cx)
                    }
                })),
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
                    )
                    .on_click(move |_, _, cx| {
                        if let Some(state) = target.current(&debugger, cx) {
                            state.update(cx, |state, cx| state.restart_session(cx));
                        }
                    }),
                );
            }
            let debugger = self.debugger.clone();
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
                )
                .on_click(move |_, _, cx| {
                    if let Some(state) = target.current(&debugger, cx) {
                        state.update(cx, |state, cx| {
                            if attached {
                                state.detach_client(cx);
                            } else {
                                state.stop_thread(cx);
                            }
                        });
                    }
                }),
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
                        ("restart-task", id),
                        format!("{} · {}", ui::t("Restart"), run.label),
                        IconName::RotateCcw,
                        Color::Success,
                        disabled.or(busy),
                    )
                    .on_click(
                        cx.listener(move |bar, _, _, cx| bar.stop(id, Some(pin.clone()), cx)),
                    ),
                );
            }
            actions.push(
                button(
                    ("stop-task", id),
                    format!("{} · {}", ui::t("Stop Task"), run.label),
                    IconName::Stop,
                    Color::Error,
                    disabled,
                )
                .on_click(cx.listener(move |bar, _, _, cx| bar.stop(id, None, cx))),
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
        let choose = cx.listener(|bar, _, window, cx| bar.resolve(None, window, cx));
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
    use task::{TaskContext, TaskTemplate};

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
            cx.update(|window, _| {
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
            });
        }
    }

    #[gpui::test]
    async fn run_toolbar_press_cannot_stop_or_restart_a_replacement_run(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::Cell, process::ExitStatus, rc::Rc};
        use workspace::{
            TerminalProvider,
            tasks::{RunningTaskControl, TaskLaunch},
        };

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
        let (toolbar, mut visual) = toolbar_fixture(cx).await;
        let cx = &mut visual;
        let workspace = toolbar.update(cx, |bar, cx| {
            bar.select(Some(task(1, "check").pin), cx);
            bar.workspace.upgrade().expect("workspace")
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
            directory_in_worktree: util::rel_path::RelPath::empty().into(),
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
                source,
                identity: Identity::Task(task.id.clone(), task.resolved.cwd.clone()),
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
