use super::{RestartSelectedRun, ShowRun, StopSelectedRun, TerminalPanel, include_run_status};
use crate::TerminalView;
use collections::HashMap;
use gpui::{
    Action, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Role, ScrollStrategy,
    Subscription, UniformListScrollHandle, WeakEntity, container_query, uniform_list,
};
use std::ops::Range;
use terminal::{TaskStatus, TaskStopReason, Terminal};
use ui::{KeyBinding, ListItem, ListItemSpacing, Tooltip, prelude::*};
use workspace::{
    Pane, Workspace,
    dock::{DockPosition, Panel, PanelEvent, PanelStatus},
    item::ItemEvent,
    tasks::TaskRun,
};

pub fn add_run_panel(
    workspace: &mut Workspace,
    choose: impl Action,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace.panel::<RunPanel>(cx).is_some() || !super::is_enabled_in_workspace(workspace, cx) {
        return;
    }
    let owner = cx.entity();
    let panel = cx.new(|cx| {
        cx.subscribe(&owner, |panel: &mut RunPanel, _, event, cx| {
            match event {
                workspace::Event::ItemAdded { item }
                    if item.downcast::<TerminalView>().is_some() => {}
                workspace::Event::ItemRemoved { item_id }
                    if panel.watchers.contains_key(item_id) => {}
                workspace::Event::PaneRemoved if !panel.watchers.is_empty() => {}
                _ => return,
            }
            panel.refresh(cx);
        })
        .detach();
        cx.observe(&owner, |panel: &mut RunPanel, workspace, cx| {
            let controls = panel.controls(workspace.read(cx), cx);
            if controls != panel.controls {
                panel.controls = controls;
                cx.notify();
            }
        })
        .detach();
        let mut panel = RunPanel {
            owner: owner.downgrade(),
            focus: cx.focus_handle().tab_stop(true),
            toolbar_focus: cx.focus_handle(),
            choose: Box::new(choose),
            entries: Vec::new(),
            watchers: HashMap::default(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            output_scroll: UniformListScrollHandle::new(),
            controls: Controls::default(),
            zoomed: false,
        };
        panel.sync(console_locations(workspace, cx), cx);
        panel.controls = panel.controls(workspace, cx);
        panel
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ShowRun, window, cx| {
        let Some(panel) = workspace.panel::<RunPanel>(cx) else {
            return;
        };
        if workspace.persistence_suspended() || workspace.has_active_modal(window, cx) {
            return;
        }
        if panel.focus_handle(cx).contains_focused(window, cx) {
            workspace.close_panel::<RunPanel>(window, cx);
            workspace.focus_center_pane(window, cx);
        } else {
            let views = console_locations(workspace, cx);
            let focused = views.iter().find_map(|entry| {
                entry
                    .view
                    .focus_handle(cx)
                    .contains_focused(window, cx)
                    .then(|| entry.view.entity_id())
            });
            panel.update(cx, |this, cx| {
                this.sync(views, cx);
                let index = this
                    .entries
                    .iter()
                    .position(|entry| Some(entry.target.view) == focused)
                    .or_else(|| this.selected_index())
                    .unwrap_or_default();
                this.select(index, cx);
            });
            workspace.reveal_panel::<RunPanel>(window, cx);
            workspace.focus_panel::<RunPanel>(window, cx);
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Editor,
    TerminalPanel,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Editor => ui::t("Editor"),
            Self::TerminalPanel => ui::t("Terminal Panel"),
        }
    }
}

struct ConsoleLocation {
    source: Source,
    pane: Entity<Pane>,
    view: Entity<TerminalView>,
}

fn console_locations(workspace: &Workspace, cx: &App) -> Vec<ConsoleLocation> {
    let mut result = Vec::new();
    let owner = workspace.weak_handle();
    let project = workspace.project().downgrade();
    let mut collect = |pane: &Entity<Pane>, source| {
        for view in pane.read(cx).items_of_type::<TerminalView>() {
            let terminal = view.read(cx);
            if terminal.workspace == owner
                && terminal.project == project
                && !terminal.preparing_transfer
            {
                result.push(ConsoleLocation {
                    source,
                    pane: pane.clone(),
                    view,
                });
            }
        }
    };
    if let Some(panel) = workspace.panel::<TerminalPanel>(cx) {
        for pane in panel.read(cx).panes() {
            collect(pane, Source::TerminalPanel);
        }
    }
    for pane in workspace.panes() {
        collect(pane, Source::Editor);
    }
    result
}

// Reruns can replace the terminal in an existing view, including with the same task ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Target {
    view: EntityId,
    terminal: EntityId,
}

#[derive(PartialEq, Eq)]
struct Entry {
    target: Target,
    terminal: WeakEntity<Terminal>,
    view: WeakEntity<TerminalView>,
    run: Option<TaskRun>,
    group_id: Option<u64>,
    source: Source,
    label: SharedString,
    status: TaskStatus,
    stop_reason: Option<TaskStopReason>,
    pid: Option<u32>,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

#[derive(Default, PartialEq, Eq)]
struct Controls {
    stop: bool,
    restart: bool,
    revoked: bool,
}

#[derive(Clone, Copy)]
enum RunAction {
    Stop,
    Restart,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct RunSnapshot {
    pub run_id: Option<u64>,
    pub group_id: Option<u64>,
    pub label: String,
    pub worktree: Option<String>,
    pub module: Option<String>,
    pub pid: Option<u32>,
    pub status: TaskStatus,
    pub exit_code: Option<i32>,
    pub stopping: bool,
    pub stopped: bool,
    pub can_stop: bool,
    pub can_restart: bool,
}

impl Entry {
    fn read(view: &Entity<TerminalView>, source: Source, cx: &App) -> Option<Self> {
        let terminal = view.read(cx).terminal();
        let state = terminal.read(cx);
        let task = state.task()?;
        let exit = state.task_exit_status();
        #[cfg(unix)]
        let signal = exit.and_then(|exit| std::os::unix::process::ExitStatusExt::signal(&exit));
        #[cfg(not(unix))]
        let signal = None;
        let label = task.spawned_task.label.trim();
        Some(Self {
            target: Target {
                view: view.entity_id(),
                terminal: terminal.entity_id(),
            },
            terminal: terminal.downgrade(),
            view: view.downgrade(),
            run: view.read(cx).task_run.clone(),
            group_id: None,
            source,
            label: if label.is_empty() {
                ui::t("Task").into()
            } else {
                label.to_owned().into()
            },
            status: task.status,
            stop_reason: task.stop_reason,
            pid: state.task_pid(),
            exit_code: exit.and_then(|status| status.code()),
            signal,
        })
    }

    fn presentation(&self) -> (IconName, Color, &'static str) {
        if let Some(reason) = self.stop_reason {
            let label = match (self.status, reason) {
                (TaskStatus::Running, _) => ui::t("Stopping…"),
                (_, TaskStopReason::User) => ui::t("Stopped by user"),
                (_, TaskStopReason::Cancelled) => ui::t("Cancelled"),
            };
            return (IconName::Stop, Color::Muted, label);
        }
        if self.signal.is_some() {
            return (IconName::XCircle, Color::Error, ui::t("Failed"));
        }
        match self.status {
            TaskStatus::Running => (IconName::PlayFilled, Color::Success, ui::t("Running")),
            TaskStatus::Completed { success: true } => {
                (IconName::Check, Color::Success, ui::t("Completed"))
            }
            TaskStatus::Completed { success: false } => {
                (IconName::XCircle, Color::Error, ui::t("Failed"))
            }
            TaskStatus::Unknown => (
                IconName::Warning,
                Color::Warning,
                ui::t("Exit status unknown"),
            ),
        }
    }

    fn location(&self, cx: &App) -> String {
        let Some(run) = &self.run else {
            return self.source.label().to_owned();
        };
        let root = run
            .worktree(cx)
            .unwrap_or_else(|| self.source.label().to_owned());
        match run.module() {
            Some(module) => format!("{root} / {module}"),
            None => root,
        }
    }

    fn outcome(&self) -> String {
        let status = self.presentation().2;
        if let Some(code) = self.exit_code {
            format!("{status} · {} {code}", ui::t("Exit code"))
        } else if let Some(signal) = self.signal {
            format!("{status} · {} {signal}", ui::t("Termination signal"))
        } else {
            status.to_owned()
        }
    }
}

pub struct RunPanel {
    owner: WeakEntity<Workspace>,
    focus: FocusHandle,
    toolbar_focus: FocusHandle,
    choose: Box<dyn Action>,
    watchers: HashMap<EntityId, Subscription>,
    entries: Vec<Entry>,
    selected: Option<Target>,
    scroll: UniformListScrollHandle,
    output_scroll: UniformListScrollHandle,
    controls: Controls,
    zoomed: bool,
}

impl RunPanel {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(workspace) = self.owner.upgrade() {
            self.sync(console_locations(workspace.read(cx), cx), cx);
            self.controls = self.controls(workspace.read(cx), cx);
        }
    }

    pub(super) fn select_console(
        &mut self,
        workspace: &Workspace,
        view: EntityId,
        cx: &mut Context<Self>,
    ) {
        self.sync(console_locations(workspace, cx), cx);
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.target.view == view)
        {
            self.select(index, cx);
        }
        self.controls = self.controls(workspace, cx);
    }

    fn sync(&mut self, views: Vec<ConsoleLocation>, cx: &mut Context<Self>) {
        let mut entries: Vec<Entry> = Vec::new();
        let mut previous = std::mem::take(&mut self.watchers);
        for ConsoleLocation { source, view, .. } in views {
            let id = view.entity_id();
            if let Some(mut entry) = Entry::read(&view, source, cx) {
                if let Some(run) = &entry.run {
                    entry.group_id = self
                        .entries
                        .iter()
                        .chain(&entries)
                        .find_map(|other| {
                            other
                                .run
                                .as_ref()
                                .filter(|prior| prior.same_group(run))
                                .and(other.group_id)
                        })
                        .or(Some(run.id()));
                }
                entries.push(entry);
            }
            // PTY output also emits UpdateTab. Only rebuild for a different task or exit state.
            let subscription = previous.remove(&id).unwrap_or_else(|| {
                let state = |view: &Entity<TerminalView>, cx: &App| {
                    let terminal = view.read(cx).terminal();
                    terminal
                        .read(cx)
                        .task()
                        .map(|task| (terminal.entity_id(), task.status, task.stop_reason))
                };
                let mut last = state(&view, cx);
                cx.subscribe(&view, move |this, view, event: &ItemEvent, cx| {
                    if matches!(event, ItemEvent::UpdateTab) {
                        let next = state(&view, cx);
                        if next != last {
                            last = next;
                            this.refresh(cx);
                        } else if this
                            .selected
                            .is_some_and(|target| target.view == view.entity_id())
                        {
                            cx.notify();
                        }
                    }
                })
            });
            self.watchers.insert(id, subscription);
        }
        // Entity IDs are reused slots, not a launch order. Keep existing rows stable when
        // a task exits and put a newly observed console before its peers.
        let previous_order: HashMap<_, _> = self
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.target, index))
            .collect();
        entries.sort_by_key(|entry| {
            (
                entry.status != TaskStatus::Running,
                previous_order.get(&entry.target).copied(),
            )
        });
        if entries == self.entries {
            return;
        }
        self.selected = if self.entries.is_empty() {
            entries.first().map(|entry| entry.target)
        } else {
            self.selected
                .filter(|target| entries.iter().any(|entry| entry.target == *target))
        };
        self.entries = entries;
        cx.notify();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries.get(index) {
            if self.selected != Some(entry.target) {
                self.output_scroll = UniformListScrollHandle::new();
            }
            self.selected = Some(entry.target);
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn selected_index(&self) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| Some(entry.target) == self.selected)
    }

    fn selection(&self) -> Option<&Entry> {
        self.entries.get(self.selected_index()?)
    }

    fn controls(&self, workspace: &Workspace, cx: &App) -> Controls {
        let Some(entry) = self.selection() else {
            return Controls::default();
        };
        let Some(run) = &entry.run else {
            return Controls::default();
        };
        let stop = entry.status == TaskStatus::Running
            && entry.stop_reason.is_none()
            && workspace.can_stop_task_run(run, cx);
        Controls {
            stop,
            restart: (stop || entry.status != TaskStatus::Running)
                && workspace.can_restart_task_run(run, cx),
            revoked: run.revoked(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_run_for_test(&self, cx: &App) -> Option<RunSnapshot> {
        let entry = self.selection()?;
        let controls = self.controls(self.owner.upgrade()?.read(cx), cx);
        Some(RunSnapshot {
            run_id: entry.run.as_ref().map(TaskRun::id),
            group_id: entry.group_id,
            label: entry.label.to_string(),
            worktree: entry.run.as_ref().and_then(|run| run.worktree(cx)),
            module: entry
                .run
                .as_ref()
                .and_then(TaskRun::module)
                .map(str::to_owned),
            pid: entry.pid,
            status: entry.status,
            exit_code: entry.exit_code,
            stopping: entry.status == TaskStatus::Running && entry.stop_reason.is_some(),
            stopped: entry.status != TaskStatus::Running && entry.stop_reason.is_some(),
            can_stop: controls.stop,
            can_restart: controls.restart,
        })
    }

    fn invoke(
        &self,
        target: Option<Target>,
        action: RunAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = target.filter(|target| Some(*target) == self.selected) else {
            return;
        };
        let panel = cx.weak_entity();
        let owner = self.owner.clone();
        window.defer(cx, move |window, cx| {
            let (Some(panel), Some(workspace)) = (panel.upgrade(), owner.upgrade()) else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                if workspace.persistence_suspended()
                    || workspace.has_active_modal(window, cx)
                    || !(workspace.is_panel_visible(panel.entity_id(), cx)
                        || workspace.agent_panel_tab_active(Self::persistent_name(), cx))
                {
                    return;
                }
                let Some(entry) = panel
                    .read(cx)
                    .selection()
                    .filter(|entry| entry.target == target)
                else {
                    return;
                };
                let Some(run) = entry.run.clone() else {
                    return;
                };
                let controls = panel.read(cx).controls(workspace, cx);
                if !match action {
                    RunAction::Stop => controls.stop,
                    RunAction::Restart => controls.restart,
                } {
                    return;
                }
                let attached = console_locations(workspace, cx).iter().any(|location| {
                    let view = location.view.read(cx);
                    location.view.entity_id() == target.view
                        && view.terminal().entity_id() == target.terminal
                        && view.task_run.as_ref() == Some(&run)
                        && !view.read_only
                });
                if !attached {
                    return;
                }
                match action {
                    RunAction::Stop => {
                        workspace.stop_task_run(&run, cx);
                    }
                    RunAction::Restart => {
                        TerminalView::restart_run(workspace, &run, window, cx);
                    }
                }
            });
        });
    }

    #[cfg(test)]
    pub(super) fn selected_view_id(&self) -> Option<EntityId> {
        self.selected.map(|target| target.view)
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let next = match (self.selected_index(), forward) {
            (Some(index), true) => index + 1,
            (Some(index), false) => index.saturating_sub(1),
            (None, true) => 0,
            (None, false) => self.entries.len().saturating_sub(1),
        };
        self.select(next, cx);
    }

    fn open(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection().is_none_or(|entry| {
            entry.target != target || entry.run.as_ref().is_some_and(TaskRun::revoked)
        }) {
            return;
        }
        let panel = cx.weak_entity();
        let owner = self.owner.clone();
        let focus = window.focused(cx);
        // Switching docks updates this panel too. Release its borrow before activating the output.
        window.defer(cx, move |window, cx| {
            let (Some(panel), Some(workspace)) = (panel.upgrade(), owner.upgrade()) else {
                return;
            };
            if panel.read(cx).selected != Some(target) || window.focused(cx) != focus {
                return;
            }
            workspace.update(cx, |workspace, cx| {
                if workspace.persistence_suspended()
                    || workspace.has_active_modal(window, cx)
                    || !(workspace.is_panel_visible(panel.entity_id(), cx)
                        || workspace.agent_panel_tab_active(Self::persistent_name(), cx))
                {
                    return;
                }
                let Some(found) = console_locations(workspace, cx).into_iter().find(|entry| {
                    let view = entry.view.read(cx);
                    let terminal = view.terminal();
                    entry.view.entity_id() == target.view
                        && terminal.entity_id() == target.terminal
                        && !view.task_run.as_ref().is_some_and(TaskRun::revoked)
                        && terminal.read(cx).task().is_some()
                }) else {
                    return;
                };
                match found.source {
                    Source::Editor => {
                        if workspace.zoomed_item().is_some() {
                            workspace.focus_center_pane(window, cx);
                        }
                        workspace.activate_item(&found.view, true, true, window, cx);
                    }
                    Source::TerminalPanel => {
                        let Some(index) = found.pane.read(cx).index_for_item(&found.view) else {
                            return;
                        };
                        let Some(terminals) = workspace.panel::<TerminalPanel>(cx) else {
                            return;
                        };
                        // An empty sibling split must not cause set_active to open a shell.
                        terminals.update(cx, |panel, _| panel.active_pane = found.pane.clone());
                        workspace.reveal_panel::<TerminalPanel>(window, cx);
                        found.pane.update(cx, |pane, cx| {
                            pane.activate_item(index, true, true, window, cx);
                        });
                    }
                }
            });
        });
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = self.owner.clone();
        let focus = self.focus.clone();
        cx.emit(PanelEvent::Close);
        window.defer(cx, move |window, cx| {
            if focus.contains_focused(window, cx)
                && let Some(workspace) = owner.upgrade()
            {
                workspace.update(cx, |workspace, cx| workspace.focus_center_pane(window, cx));
            }
        });
    }

    fn row(
        &self,
        index: usize,
        width: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let entry = self.entries.get(index)?;
        let target = entry.target;
        let selected = self.selected == Some(target);
        let (icon, color, status) = entry.presentation();
        let source = entry.source.label();
        let description = match (&entry.run, entry.group_id) {
            (Some(run), Some(group)) => format!(
                "{} · {} #{group} · {} #{} · {}",
                entry.location(cx),
                ui::t("Task group"),
                ui::t("Run"),
                run.id(),
                entry.outcome()
            ),
            _ => format!("{source} · {status}"),
        };
        let title = entry.label.clone();
        let display_title = if let Some(module) = entry.run.as_ref().and_then(TaskRun::module)
            && self.entries.iter().any(|other| {
                other.label == title && other.run.as_ref().and_then(TaskRun::module) != Some(module)
            }) {
            SharedString::from(format!("{title} · {module}"))
        } else {
            title.clone()
        };
        let id = (
            ElementId::from(("run-console", target.view)),
            target.terminal.as_u64().to_string(),
        );
        Some(
            div()
                .w_full()
                .debug_selector(move || format!("run-output-{index}"))
                .child(
                    ListItem::new(id)
                        .inset(true)
                        .aria_role(Role::ListBoxOption)
                        .aria_label(title.clone())
                        .aria_description(description.clone())
                        .spacing(ListItemSpacing::Sparse)
                        .toggle_state(selected)
                        .when(selected, |row| row.aria_active_descendant())
                        .focused(selected && self.focus.is_focused(window))
                        .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Label::new(display_title).truncate_middle()),
                                )
                                .when_some(entry.run.as_ref(), |row, run| {
                                    row.child(
                                        Label::new(format!("#{}", run.id()))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                })
                                .when(
                                    entry.run.is_none() && width > rems(26.) * window.rem_size(),
                                    |row| {
                                        row.child(
                                            Label::new(source)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    },
                                )
                                .when(width > rems(16.) * window.rem_size(), |row| {
                                    row.child(
                                        Label::new(status)
                                            .size(LabelSize::Small)
                                            .color(color)
                                            .truncate(),
                                    )
                                }),
                        )
                        .tooltip(move |_, cx| {
                            Tooltip::with_meta(title.clone(), None, description.clone(), cx)
                        })
                        .on_click(cx.listener(
                            move |this, event: &gpui::ClickEvent, window, cx| {
                                if let Some(index) =
                                    this.entries.iter().position(|entry| entry.target == target)
                                {
                                    this.select(index, cx);
                                    window.focus(&this.focus, cx);
                                    if event.click_count() > 1 {
                                        this.open(target, window, cx);
                                    }
                                }
                            },
                        )),
                ),
        )
    }
}

impl Focusable for RunPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<PanelEvent> for RunPanel {}

impl Panel for RunPanel {
    fn persistent_name() -> &'static str {
        "RunPanel"
    }

    fn panel_key() -> &'static str {
        Self::persistent_name()
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(284.)
    }

    fn activation_priority(&self) -> u32 {
        11
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::PlayOutlined)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Run"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ShowRun)
    }

    fn is_zoomed(&self, _: &Window, _: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }

    fn button_status(&self, _: &App) -> PanelStatus {
        let mut status = PanelStatus::default();
        for entry in &self.entries {
            status.activity =
                include_run_status(status.activity, entry.status, entry.stop_reason.is_some());
        }
        status
    }
}

impl RunPanel {
    fn header(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        let (zoom, zoom_label) = if self.zoomed {
            (IconName::Minimize, ui::t("Restore"))
        } else {
            (IconName::Maximize, ui::t("Maximize Panel"))
        };
        ui::tool_window_header(ui::t("Run"), cx)
            .track_focus(&self.toolbar_focus)
            .overflow_x_scroll()
            .child(
                div().min_w_0().flex_1().overflow_hidden().child(
                    Label::new(ui::t("Run"))
                        .weight(gpui::FontWeight::SEMIBOLD)
                        .truncate(),
                ),
            )
            .when(!self.entries.is_empty(), |header| {
                let title = ui::t("Choose Run Configuration");
                let action = self.choose.boxed_clone();
                let shortcut =
                    KeyBinding::for_action(action.as_ref(), cx).keyboard_shortcut_text(window, cx);
                header
                    .child(
                        IconButton::toolbar("run-choose", IconName::PlayFilled, title)
                            .icon_color(Color::Success)
                            .when_some(shortcut, |button, shortcut| {
                                button.aria_keyshortcuts(shortcut)
                            })
                            .tooltip(Tooltip::for_action_title(title, action.as_ref()))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(action.boxed_clone(), cx)
                            }),
                    )
                    .when_some(self.selected, |header, target| {
                        let restart = ui::t("Restart selected run");
                        let stop = ui::t("Stop selected run");
                        header
                            .child(
                                IconButton::toolbar(
                                    ("run-restart", target.terminal),
                                    IconName::Rerun,
                                    restart,
                                )
                                .disabled(!self.controls.restart)
                                .icon_color(Color::Success)
                                .tooltip(Tooltip::for_action_title_in(
                                    restart,
                                    &RestartSelectedRun,
                                    &self.focus,
                                ))
                                .when_some(
                                    KeyBinding::for_action_in(&RestartSelectedRun, &self.focus, cx)
                                        .keyboard_shortcut_text(window, cx),
                                    |button, shortcut| button.aria_keyshortcuts(shortcut),
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.invoke(Some(target), RunAction::Restart, window, cx)
                                    },
                                )),
                            )
                            .child(
                                IconButton::toolbar(
                                    ("run-stop", target.terminal),
                                    IconName::Stop,
                                    stop,
                                )
                                .disabled(!self.controls.stop)
                                .icon_color(Color::Error)
                                .tooltip(Tooltip::for_action_title_in(
                                    stop,
                                    &StopSelectedRun,
                                    &self.focus,
                                ))
                                .when_some(
                                    KeyBinding::for_action_in(&StopSelectedRun, &self.focus, cx)
                                        .keyboard_shortcut_text(window, cx),
                                    |button, shortcut| button.aria_keyshortcuts(shortcut),
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.invoke(Some(target), RunAction::Stop, window, cx)
                                    },
                                )),
                            )
                            .child(
                                IconButton::toolbar(
                                    ("run-open-output", target.terminal),
                                    IconName::ArrowUpRight,
                                    ui::t("Open original output"),
                                )
                                .disabled(self.controls.revoked)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| this.open(target, window, cx),
                                )),
                            )
                    })
            })
            .child(
                IconButton::toolbar("run-zoom", zoom, zoom_label).on_click(cx.listener(
                    |this, _, _, cx| {
                        cx.emit(if this.zoomed {
                            PanelEvent::ZoomOut
                        } else {
                            PanelEvent::ZoomIn
                        })
                    },
                )),
            )
            .child(
                IconButton::toolbar("run-hide", IconName::Dash, ui::t("Hide Tool Window"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
    }

    fn interactive_console(&self, entry: &Entry, cx: &App) -> Option<Entity<TerminalView>> {
        let run = entry.run.as_ref()?;
        let view = entry.view.upgrade()?;
        let workspace = self.owner.upgrade()?;
        let workspace = workspace.read(cx);
        let panel = workspace.panel::<TerminalPanel>(cx)?;
        // A terminal has exactly one layout owner. A second render at another
        // size would resize its PTY and redirect keyboard focus on every frame.
        if entry.source != Source::TerminalPanel
            || run.revoked()
            || workspace.is_panel_visible(panel.entity_id(), cx)
            || workspace.agent_panel_tab_active(TerminalPanel::persistent_name(), cx)
            || workspace.persistence_suspended()
            || view.read(cx).task_run.as_ref() != Some(run)
            || view.read(cx).terminal().entity_id() != entry.target.terminal
            || view.read(cx).preparing_transfer
            || view.read(cx).is_read_only()
            || !panel
                .read(cx)
                .panes()
                .into_iter()
                .any(|pane| pane.read(cx).index_for_item(&view).is_some())
        {
            return None;
        }
        Some(view)
    }

    fn output(&self, entry: &Entry, cx: &App) -> impl IntoElement + use<> {
        let console = div()
            .id(("run-console-output", entry.target.terminal))
            .debug_selector(|| "run-console-output".into())
            .role(Role::Region)
            .aria_label(ui::t("Console"))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .px_2()
            .py_1();
        if let Some(view) = self.interactive_console(entry, cx) {
            return console.child(view);
        }
        let terminal = entry.terminal.upgrade();
        let lines = terminal
            .as_ref()
            .filter(|_| !self.controls.revoked)
            .map_or(0, |terminal| {
                let terminal = terminal.read(cx);
                let lines = terminal.used_lines();
                if lines == 1
                    && terminal
                        .task_output_rows(0..1)
                        .first()
                        .is_none_or(String::is_empty)
                {
                    0
                } else {
                    lines
                }
            });
        if lines == 0 {
            let message = if self.controls.revoked {
                ui::t("Access revoked")
            } else if entry.status == TaskStatus::Running {
                ui::t("No output yet")
            } else {
                ui::t("No output")
            };
            return console.child(Label::new(message).color(Color::Muted));
        }
        if self.output_scroll.is_scrolled_to_end() != Some(false) {
            self.output_scroll.scroll_to_bottom();
        }
        let terminal = entry.terminal.clone();
        console.child(
            uniform_list(
                ("run-console-lines", entry.target.terminal),
                lines,
                move |range, _, cx| {
                    let Some(terminal) = terminal.upgrade() else {
                        return Vec::new();
                    };
                    terminal
                        .read(cx)
                        .task_output_rows(range)
                        .into_iter()
                        .map(|line| {
                            div()
                                .h(rems(1.35))
                                .child(Label::new(line).buffer_font(cx).single_line())
                        })
                        .collect::<Vec<_>>()
                },
            )
            .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
            .track_scroll(&self.output_scroll)
            .size_full(),
        )
    }

    fn details(&self, cx: &App) -> impl IntoElement + use<> {
        let details = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background);
        let Some(entry) = self.selection() else {
            return details
                .items_center()
                .justify_center()
                .child(Label::new(ui::t("Select a run")).color(Color::Muted));
        };
        let (icon, color, _) = entry.presentation();
        let outcome = entry.outcome();
        let location = entry.location(cx);
        let group = entry.run.as_ref().zip(entry.group_id).map(|(run, group)| {
            format!(
                "{} #{group} · {} #{}",
                ui::t("Task group"),
                ui::t("Run"),
                run.id()
            )
        });
        let process = entry.pid.map(|pid| format!("PID {pid}"));
        let description = [
            Some(entry.label.to_string()),
            Some(location.clone()),
            group.clone(),
            process.clone(),
            Some(outcome.clone()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        details
            .child(
                v_flex()
                    .id(("run-console-info", entry.target.terminal))
                    .debug_selector(|| "run-console-info".into())
                    .role(Role::Status)
                    .aria_label(description.clone())
                    .tooltip(Tooltip::text(description))
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .bg(cx.theme().colors().panel_background)
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .gap_2()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .child(Icon::new(icon).size(IconSize::Small).color(color))
                            .child(
                                div().flex_1().min_w_0().overflow_hidden().child(
                                    Label::new(entry.label.clone())
                                        .weight(gpui::FontWeight::SEMIBOLD)
                                        .truncate(),
                                ),
                            )
                            .child(
                                Label::new(outcome)
                                    .size(LabelSize::Small)
                                    .color(color)
                                    .truncate(),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div().flex_1().min_w_0().overflow_hidden().child(
                                    Label::new(location)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate_middle(),
                                ),
                            )
                            .when_some(group, |row, group| {
                                row.child(
                                    Label::new(group)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                            })
                            .when_some(process, |row, process| {
                                row.child(
                                    Label::new(process).size(LabelSize::Small).buffer_font(cx),
                                )
                            }),
                    ),
            )
            .child(self.output(entry, cx))
    }

    fn content(
        &self,
        size: gpui::Size<Pixels>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let narrow = size.width < rems(36.) * window.rem_size();
        let width = if narrow {
            size.width
        } else {
            (size.width * 0.29).clamp(rems(14.) * window.rem_size(), rems(23.) * window.rem_size())
        };
        let list = div()
            .id("run-panel-consoles")
            .role(Role::ListBox)
            .aria_label(ui::t("Run"))
            .w(width)
            .flex_none()
            .min_h_0()
            .overflow_hidden()
            .border_color(cx.theme().colors().border_variant)
            .map(|list| {
                if narrow {
                    list.h((size.height * 0.36).min(rems(6.) * window.rem_size()))
                        .border_b_1()
                } else {
                    list.h_full().border_r_1()
                }
            })
            .child(
                uniform_list(
                    "run-console-list",
                    self.entries.len(),
                    cx.processor(move |this, range: Range<usize>, window, cx| {
                        range
                            .filter_map(|index| this.row(index, width, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .size_full(),
            );
        div()
            .flex()
            .size_full()
            .overflow_hidden()
            .when(narrow, |layout| layout.flex_col())
            .child(list)
            .child(self.details(cx))
    }

    fn empty(&self, cx: &App) -> impl IntoElement + use<> {
        let action = self.choose.boxed_clone();
        let label = ui::t("Choose Run Configuration");
        let empty = ui::t("No task results in this workspace.");
        v_flex()
            .id("run-panel-empty")
            .debug_selector(|| "run-panel-empty".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .min_h(relative(1.))
                    .p_2()
                    .gap_2()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("run-empty-status")
                            .role(Role::Status)
                            .aria_label(empty)
                            .child(Label::new(empty).color(Color::Muted)),
                    )
                    .child(
                        Button::new("run-choose", label)
                            .aria_label(label)
                            .tab_index(0_isize)
                            .start_icon(
                                Icon::new(IconName::PlayFilled)
                                    .color(Color::Success)
                                    .size(IconSize::Small),
                            )
                            .key_binding(KeyBinding::for_action(action.as_ref(), cx))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(action.boxed_clone(), cx)
                            }),
                    ),
            )
    }

    fn bind_tab(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        let keys = cx.listener(move |this, event: &gpui::KeystrokeEvent, window, cx| {
            let key = &event.keystroke;
            if key.key != "tab"
                || key.modifiers.alt
                || key.modifiers.platform
                || key.modifiers.control
                || window.window_handle() != handle
                || window.has_pending_keystrokes()
                || !(this.focus.is_focused(window)
                    || this.toolbar_focus.contains_focused(window, cx))
            {
                return;
            }
            // Tab shares menu::SelectNext with Down. Preserve user bindings and chords.
            let (bindings, pending) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(key), &event.context_stack);
            if pending
                || bindings.first().is_none_or(|binding| {
                    !binding.action().as_any().is::<menu::SelectNext>()
                        && !binding.action().as_any().is::<menu::SelectPrevious>()
                })
            {
                return;
            }
            if key.modifiers.shift {
                let from_toolbar = this.toolbar_focus.contains_focused(window, cx);
                window.focus_prev(cx);
                if from_toolbar && !this.toolbar_focus.contains_focused(window, cx) {
                    window.focus(&this.focus, cx);
                }
            } else {
                if this.focus.is_focused(window) {
                    window.focus(&this.toolbar_focus, cx);
                }
                window.focus_next(cx);
            }
            cx.stop_propagation();
        });
        window.use_keyed_state(("run-panel-tab", cx.entity_id()), cx, |_, cx| {
            cx.intercept_keystrokes(keys)
        });
    }
}

impl Render for RunPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.bind_tab(window, cx);
        if let Some(owner) = self.owner.upgrade() {
            self.controls = self.controls(owner.read(cx), cx);
        }
        let panel = v_flex()
            .id("run-panel")
            .debug_selector(|| "run-panel".into())
            .key_context("RunPanel")
            .track_focus(&self.focus)
            .tab_group()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
            .on_action(cx.listener(|this, _: &StopSelectedRun, window, cx| {
                cx.stop_propagation();
                this.invoke(this.selected, RunAction::Stop, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RestartSelectedRun, window, cx| {
                cx.stop_propagation();
                this.invoke(this.selected, RunAction::Restart, window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectFirst, _, cx| this.select(0, cx)))
            .on_action(cx.listener(|this, _: &menu::SelectLast, _, cx| {
                this.select(this.entries.len().saturating_sub(1), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if !this.focus.is_focused(window) {
                    cx.propagate();
                } else if let Some(entry) = this.selection() {
                    if let Some(view) = this.interactive_console(entry, cx) {
                        window.focus(&view.focus_handle(cx), cx);
                    } else {
                        this.open(entry.target, window, cx);
                    }
                } else if this.entries.is_empty() {
                    window.dispatch_action(this.choose.boxed_clone(), cx);
                }
            }))
            .child(self.header(window, cx));
        if self.entries.is_empty() {
            return panel.child(self.empty(cx));
        }
        let handle = cx.entity();
        panel.child(
            div().flex_1().min_h_0().overflow_hidden().child(
                container_query(move |size, window, cx| {
                    handle.update(cx, |this, cx| this.content(size, window, cx))
                })
                .size_full(),
            ),
        )
    }
}
