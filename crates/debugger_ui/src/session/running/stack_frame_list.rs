use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use dap::adapters::DebugAdapterName;
use dap::{StackFrameId, StoppedEventReason};
use db::kvp::KeyValueStore;
use gpui::{
    Action, AnyElement, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ListState, Role,
    Subscription, Task, TaskExt, WeakEntity, list,
};
use util::{debug_panic, paths::PathStyle};

use crate::ToggleUserFrames;
use language::PointUtf16;
use project::debugger::breakpoint_store::ActiveStackFrame;
use project::debugger::session::{
    Session, SessionEndReason, SessionEvent, StackFrame, ThreadId, ThreadStatus,
};
use project::{ProjectItem, ProjectPath};
use ui::{Tooltip, WithScrollbar, prelude::*};
use workspace::{Workspace, WorkspaceId};

use super::RunningState;

#[derive(Debug)]
pub enum StackFrameListEvent {
    SelectedStackFrameChanged(StackFrameId),
    BuiltEntries,
}

/// Represents the filter applied to the stack frame list
#[derive(PartialEq, Eq, Copy, Clone, Debug)]
pub(crate) enum StackFrameFilter {
    /// Show all frames
    All,
    /// Show only frames from the user's code
    OnlyUserFrames,
}

impl StackFrameFilter {
    fn from_str_or_default(s: impl AsRef<str>) -> Self {
        match s.as_ref() {
            "user" => StackFrameFilter::OnlyUserFrames,
            "all" => StackFrameFilter::All,
            _ => StackFrameFilter::All,
        }
    }
}

impl From<StackFrameFilter> for String {
    fn from(filter: StackFrameFilter) -> Self {
        match filter {
            StackFrameFilter::All => "all".to_string(),
            StackFrameFilter::OnlyUserFrames => "user".to_string(),
        }
    }
}

pub(crate) fn stack_frame_filter_key(
    adapter_name: &DebugAdapterName,
    workspace_id: WorkspaceId,
) -> String {
    let database_id: i64 = workspace_id.into();
    format!("stack-frame-list-filter-{}-{}", adapter_name.0, database_id)
}

pub struct StackFrameList {
    focus_handle: FocusHandle,
    _subscription: Subscription,
    session: Entity<Session>,
    state: WeakEntity<RunningState>,
    entries: Vec<StackFrameEntry>,
    workspace: WeakEntity<Workspace>,
    selected_ix: Option<usize>,
    opened_stack_frame_id: Option<StackFrameId>,
    displayed_for: Option<(ThreadId, u64)>,
    navigation: u64,
    list_state: ListState,
    list_filter: StackFrameFilter,
    filter_entries_indices: Vec<usize>,
    error: Option<SharedString>,
    _refresh_task: Task<()>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StackFrameEntry {
    Normal(dap::StackFrame),
    /// Used to indicate that the frame is artificial and is a visual label or separator
    Label(dap::StackFrame),
    Collapsed(Vec<dap::StackFrame>),
}

impl StackFrameList {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        session: Entity<Session>,
        state: WeakEntity<RunningState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        let _subscription =
            cx.subscribe_in(&session, window, |this, _, event, window, cx| match event {
                SessionEvent::Threads => {
                    this.schedule_refresh(false, window, cx);
                }
                SessionEvent::Stopped(..)
                | SessionEvent::StackTrace
                | SessionEvent::HistoricSnapshotSelected => {
                    this.schedule_refresh(true, window, cx);
                }
                _ => {}
            });

        let list_state = ListState::new(0, gpui::ListAlignment::Top, px(1000.));

        let list_filter = workspace
            .read_with(cx, |workspace, _| workspace.database_id())
            .ok()
            .flatten()
            .and_then(|database_id| {
                let key = stack_frame_filter_key(&session.read(cx).adapter(), database_id);
                KeyValueStore::global(cx)
                    .read_kvp(&key)
                    .ok()
                    .flatten()
                    .map(StackFrameFilter::from_str_or_default)
            })
            .unwrap_or(StackFrameFilter::All);

        let mut this = Self {
            session,
            workspace,
            focus_handle,
            state,
            _subscription,
            entries: Default::default(),
            filter_entries_indices: Vec::default(),
            error: None,
            selected_ix: None,
            opened_stack_frame_id: None,
            displayed_for: None,
            navigation: 0,
            list_filter,
            list_state,
            _refresh_task: Task::ready(()),
        };
        this.schedule_refresh(true, window, cx);
        this
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &Vec<StackFrameEntry> {
        &self.entries
    }

    #[cfg(test)]
    pub(crate) fn flatten_entries(
        &self,
        show_collapsed: bool,
        show_labels: bool,
    ) -> Vec<dap::StackFrame> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(ix, _)| {
                self.list_filter == StackFrameFilter::All
                    || self
                        .filter_entries_indices
                        .binary_search_by_key(&ix, |ix| ix)
                        .is_ok()
            })
            .flat_map(|(_, frame)| match frame {
                StackFrameEntry::Normal(frame) => vec![frame.clone()],
                StackFrameEntry::Label(frame) if show_labels => vec![frame.clone()],
                StackFrameEntry::Collapsed(frames) if show_collapsed => frames.clone(),
                _ => vec![],
            })
            .collect::<Vec<_>>()
    }

    fn stack_frames(&self, cx: &mut App) -> Result<Vec<StackFrame>> {
        if let Ok(Some(thread_id)) = self.state.read_with(cx, |state, _| state.thread_id) {
            self.session
                .update(cx, |this, cx| this.stack_frames(thread_id, cx))
        } else {
            Ok(Vec::default())
        }
    }

    #[cfg(test)]
    pub(crate) fn dap_stack_frames(&self, cx: &mut App) -> Vec<dap::StackFrame> {
        match self.list_filter {
            StackFrameFilter::All => self
                .stack_frames(cx)
                .unwrap_or_default()
                .into_iter()
                .map(|stack_frame| stack_frame.dap)
                .collect(),
            StackFrameFilter::OnlyUserFrames => self
                .filter_entries_indices
                .iter()
                .map(|ix| match &self.entries[*ix] {
                    StackFrameEntry::Label(label) => label,
                    StackFrameEntry::Collapsed(_) => panic!("Collapsed tabs should not be visible"),
                    StackFrameEntry::Normal(frame) => frame,
                })
                .cloned()
                .collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn list_filter(&self) -> StackFrameFilter {
        self.list_filter
    }

    pub fn opened_stack_frame_id(&self) -> Option<StackFrameId> {
        self.opened_stack_frame_id
    }

    pub(super) fn schedule_refresh(
        &mut self,
        select_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const REFRESH_DEBOUNCE: Duration = Duration::from_millis(20);

        self._refresh_task = cx.spawn_in(window, async move |this, cx| {
            let debounce = this
                .update(cx, |this, cx| {
                    let new_stack_frames = this.stack_frames(cx);
                    new_stack_frames.unwrap_or_default().is_empty() && !this.entries.is_empty()
                })
                .ok()
                .unwrap_or_default();

            if debounce {
                cx.background_executor().timer(REFRESH_DEBOUNCE).await;
            }
            this.update_in(cx, |this, window, cx| {
                this.build_entries(select_first, window, cx);
            })
            .ok();
        })
    }

    pub fn build_entries(
        &mut self,
        open_first_stack_frame: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let displayed_for = self
            .state
            .upgrade()
            .and_then(|state| state.read(cx).thread_id)
            .map(|thread| (thread, self.session.read(cx).pause_generation()));
        if self.displayed_for != displayed_for {
            self.displayed_for = displayed_for;
            self.opened_stack_frame_id = None;
            self.selected_ix = None;
        }
        let old_selected_frame_id = self
            .selected_ix
            .and_then(|ix| self.entries.get(ix))
            .and_then(|entry| match entry {
                StackFrameEntry::Normal(stack_frame) => Some(stack_frame.id),
                StackFrameEntry::Collapsed(_) | StackFrameEntry::Label(_) => None,
            });
        let mut entries = Vec::new();
        let mut collapsed_entries = Vec::new();
        let mut first_stack_frame = None;
        let mut first_stack_frame_with_path = None;

        let stack_frames = match self.stack_frames(cx) {
            Ok(stack_frames) => stack_frames,
            Err(e) => {
                self.error = Some(format!("{}", e).into());
                self.entries.clear();
                self.opened_stack_frame_id = None;
                self.selected_ix = None;
                self.list_state.reset(0);
                self.filter_entries_indices.clear();
                cx.emit(StackFrameListEvent::BuiltEntries);
                cx.notify();
                return;
            }
        };

        // Clear the error on a successful fetch so a transient failure (e.g.
        // Delve's "unknown goroutine" at boot) doesn't leave a sticky banner.
        self.error = None;

        let worktree_prefixes: Vec<_> = self
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .visible_worktrees(cx)
                    .map(|tree| tree.read(cx).abs_path())
                    .collect()
            })
            .unwrap_or_default();

        let mut filter_entries_indices = Vec::default();
        for stack_frame in stack_frames.iter() {
            let source_path = Self::abs_path_from_stack_frame(&stack_frame.dap);
            let frame_in_visible_worktree = source_path
                .as_ref()
                .is_some_and(|path| worktree_prefixes.iter().any(|tree| path.starts_with(tree)));

            if !collapsed_entries.is_empty()
                && !matches!(
                    stack_frame.dap.presentation_hint,
                    Some(
                        dap::StackFramePresentationHint::Deemphasize
                            | dap::StackFramePresentationHint::Subtle
                    )
                )
            {
                entries.push(StackFrameEntry::Collapsed(std::mem::take(
                    &mut collapsed_entries,
                )));
            }
            match stack_frame.dap.presentation_hint {
                Some(dap::StackFramePresentationHint::Deemphasize)
                | Some(dap::StackFramePresentationHint::Subtle) => {
                    collapsed_entries.push(stack_frame.dap.clone());
                }
                Some(dap::StackFramePresentationHint::Label) => {
                    entries.push(StackFrameEntry::Label(stack_frame.dap.clone()));
                }
                _ => {
                    first_stack_frame.get_or_insert(entries.len());
                    if source_path.is_some() {
                        first_stack_frame_with_path.get_or_insert(entries.len());
                    }
                    entries.push(StackFrameEntry::Normal(stack_frame.dap.clone()));
                    if frame_in_visible_worktree {
                        filter_entries_indices.push(entries.len() - 1);
                    }
                }
            }
        }

        let collapsed_entries = std::mem::take(&mut collapsed_entries);
        if !collapsed_entries.is_empty() {
            entries.push(StackFrameEntry::Collapsed(collapsed_entries));
        }
        if entries.is_empty() {
            self.opened_stack_frame_id = None;
            self.selected_ix = None;
        }
        self.entries = entries;
        self.filter_entries_indices = filter_entries_indices;

        self.list_state.reset(self.visible_len());
        if let Some(ix) = first_stack_frame_with_path
            .or(first_stack_frame)
            .filter(|_| open_first_stack_frame)
        {
            self.select_ix(Some(ix), cx);
            self.activate_selected_entry(window, cx);
        } else if let Some(old_selected_frame_id) = old_selected_frame_id {
            let ix = self.entries.iter().position(|entry| match entry {
                StackFrameEntry::Normal(frame) => frame.id == old_selected_frame_id,
                StackFrameEntry::Collapsed(_) | StackFrameEntry::Label(_) => false,
            });
            self.selected_ix = ix;
        }

        self.selected_ix = self
            .selected_ix
            .filter(|ix| self.visible_index(*ix).is_some());
        cx.emit(StackFrameListEvent::BuiltEntries);
        cx.notify();
    }

    pub fn go_to_stack_frame(
        &mut self,
        stack_frame_id: StackFrameId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(stack_frame) = self
            .entries
            .iter()
            .flat_map(|entry| match entry {
                StackFrameEntry::Label(_) => &[],
                StackFrameEntry::Normal(stack_frame) => std::slice::from_ref(stack_frame),
                StackFrameEntry::Collapsed(stack_frames) => stack_frames.as_slice(),
            })
            .find(|stack_frame| stack_frame.id == stack_frame_id)
            .cloned()
        else {
            return Task::ready(Err(anyhow!("No stack frame for ID")));
        };
        self.go_to_stack_frame_inner(stack_frame, false, window, cx)
    }

    pub(super) fn show_execution_point(
        &mut self,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let session = self.session.read(cx);
        if session.active_snapshot_index().is_some()
            || self.displayed_for != Some((thread, session.pause_generation()))
        {
            return None;
        }
        let frame = session.top_step_in_frame(thread)?.clone();
        if !session.frame_is_current(thread, session.pause_generation(), &frame) {
            return None;
        }
        Self::abs_path_from_stack_frame(&frame)?;
        if let Some(index) = self.entries.iter().position(
            |entry| matches!(entry, StackFrameEntry::Collapsed(frames) if frames.contains(&frame)),
        ) {
            self.expand_collapsed_entry(index, cx);
        }
        let index = self.entries.iter().position(
            |entry| matches!(entry, StackFrameEntry::Normal(candidate) if candidate == &frame),
        )?;
        let visible = self.visible_index(index);
        self.select_ix(visible.map(|_| index), cx);
        if let Some(index) = visible {
            self.list_state.scroll_to_reveal_item(index);
        }
        Some(self.go_to_stack_frame_inner(frame, true, window, cx))
    }

    fn navigation_workspace(
        &self,
        navigation: u64,
        thread: ThreadId,
        generation: u64,
        frame: &dap::StackFrame,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let workspace = self.workspace.upgrade()?;
        let owner = workspace.read(cx);
        if self.navigation != navigation
            || self.displayed_for != Some((thread, generation))
            || self.opened_stack_frame_id != Some(frame.id)
            || !self
                .session
                .read(cx)
                .frame_is_current(thread, generation, frame)
            || owner.persistence_suspended()
            || !crate::run_toolbar::current_workspace(owner, &self.workspace, cx)
        {
            return None;
        }
        let active = owner
            .panel::<crate::DebugPanel>(cx)?
            .read(cx)
            .active_session()?;
        let state = active.read(cx).running_state();
        (state.downgrade() == self.state && state.read(cx).thread_id == Some(thread))
            .then_some(workspace)
    }

    fn go_to_stack_frame_inner(
        &mut self,
        stack_frame: dap::StackFrame,
        move_caret: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some((thread, generation)) = self.displayed_for else {
            return Task::ready(Ok(()));
        };
        if !self
            .session
            .read(cx)
            .frame_is_current(thread, generation, &stack_frame)
        {
            return Task::ready(Ok(()));
        }
        let stack_frame_id = stack_frame.id;
        self.opened_stack_frame_id = Some(stack_frame_id);
        self.navigation = self.navigation.wrapping_add(1);
        let navigation = self.navigation;
        cx.emit(StackFrameListEvent::SelectedStackFrameChanged(
            stack_frame_id,
        ));
        let Some(abs_path) = Self::abs_path_from_stack_frame(&stack_frame) else {
            // Native and generated frames may expose variables without a file.
            return Task::ready(Ok(()));
        };
        cx.spawn_in(window, async move |this, cx| {
            let current = |list: &Self, cx: &App| {
                list.navigation_workspace(navigation, thread, generation, &stack_frame, cx)
            };
            let Some(project) = this.read_with(cx, |list, cx| {
                current(list, cx).map(|owner| owner.read(cx).project().clone())
            })?
            else {
                return Ok(());
            };
            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(&abs_path, false, cx)
                })
                .await?;
            let Some(load) = this.update(cx, |list, cx| {
                current(list, cx)?;
                Some(project.update(cx, |project, cx| {
                    project.open_buffer(
                        ProjectPath {
                            worktree_id: worktree.read(cx).id(),
                            path: relative_path,
                        },
                        cx,
                    )
                }))
            })?
            else {
                return Ok(());
            };
            let buffer = load.await?;
            this.update_in(cx, |list, window, cx| {
                let Some(workspace) = current(list, cx) else {
                    return Ok(());
                };
                if project::debugger::breakpoint_store::BreakpointStore::abs_path_from_buffer(
                    &buffer, cx,
                )
                .as_ref()
                    != Some(&abs_path)
                {
                    return Ok(());
                }
                let project_path = buffer
                    .read(cx)
                    .project_path(cx)
                    .context("Could not select a stack frame for unnamed buffer")?;
                let point = PointUtf16::new(
                    u32::try_from(stack_frame.line.saturating_sub(1))?,
                    u32::try_from(stack_frame.column.saturating_sub(1))?,
                );
                let point = buffer
                    .read(cx)
                    .clip_point_utf16(text::Unclipped(point), language::Bias::Left);
                let position = buffer.read(cx).snapshot().anchor_after(point);
                let store = project.read(cx).breakpoint_store();
                // Opening an already loaded buffer synchronously leaves no gap between the
                // final suspension check, replacing the preview and installing the marker.
                let editor = workspace.update(cx, |workspace, cx| {
                    if workspace.is_agent_mode() {
                        workspace.show_agent_editor(window, cx);
                    }
                    let pane = store
                        .read(cx)
                        .active_debug_line_pane_id()
                        .and_then(|id| workspace.pane_for_entity_id(id))
                        .or_else(|| {
                            workspace
                                .panes()
                                .iter()
                                .find(|pane| {
                                    pane.read(cx)
                                        .active_item()
                                        .and_then(|item| item.project_path(cx))
                                        .is_some_and(|path| path == project_path)
                                })
                                .cloned()
                        });
                    workspace.open_project_item::<editor::Editor>(
                        pane,
                        buffer.clone(),
                        true,
                        true,
                        true,
                        true,
                        window,
                        cx,
                    )
                });
                if move_caret {
                    let point = buffer.read(cx).point_utf16_to_point(point);
                    editor.update(cx, |editor, cx| {
                        editor.change_selections(
                            editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()),
                            window,
                            cx,
                            |selections| selections.select_ranges([point..point]),
                        );
                    });
                }
                // A newly added preview has not yet emitted the event that populates
                // the workspace's pane-by-item cache.
                let pane_id = workspace
                    .read(cx)
                    .panes()
                    .iter()
                    .find(|pane| pane.read(cx).index_for_item(&editor).is_some())
                    .map(|pane| pane.entity_id())
                    .context("Execution editor no longer belongs to the workspace")?;
                store.update(cx, |store, cx| {
                    store.set_active_debug_pane_id(pane_id);
                    store.set_active_position(
                        ActiveStackFrame {
                            session_id: list.session.read(cx).session_id(),
                            thread_id: thread,
                            stack_frame_id,
                            path: abs_path,
                            position,
                        },
                        cx,
                    );
                });
                Ok(())
            })?
        })
    }

    pub(crate) fn abs_path_from_stack_frame(stack_frame: &dap::StackFrame) -> Option<Arc<Path>> {
        let raw = stack_frame.source.as_ref()?.path.as_deref()?;
        if raw.starts_with("file:") {
            return project::java_project::parse_java_uri(raw)?
                .to_file_path()
                .ok()
                .map(Arc::from);
        }
        let path = Path::new(raw);
        (PathStyle::Unix.is_absolute(path) || PathStyle::Windows.is_absolute(path))
            .then(|| Arc::from(path))
    }

    fn restart_stack_frame(&mut self, frame: &dap::StackFrame, cx: &mut Context<Self>) {
        let Some((thread, generation)) = self.displayed_for else {
            return;
        };
        let session = self.session.read(cx);
        if session.active_snapshot_index().is_some()
            || !session.frame_is_current(thread, generation, frame)
            || frame.can_restart == Some(false)
            || session.capabilities().supports_restart_frame != Some(true)
        {
            return;
        }
        self.session
            .update(cx, |state, cx| state.restart_stack_frame(frame.id, cx));
    }

    fn render_label_entry(
        &self,
        stack_frame: &dap::StackFrame,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .rounded_md()
            .justify_between()
            .w_full()
            .group("")
            .id(("label-stack-frame", stack_frame.id))
            .p_1()
            .on_any_mouse_down(|_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                v_flex().justify_center().gap_0p5().child(
                    Label::new(stack_frame.name.clone())
                        .size(LabelSize::Small)
                        .weight(FontWeight::BOLD)
                        .truncate()
                        .color(Color::Info),
                ),
            )
            .into_any()
    }

    fn render_normal_entry(
        &self,
        ix: usize,
        stack_frame: &dap::StackFrame,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_selected_frame = Some(ix) == self.selected_ix;
        let source = stack_frame.source.as_ref();
        let file = source
            .and_then(|source| source.name.as_deref().or(source.path.as_deref()))
            .and_then(|name| name.rsplit(['/', '\\']).find(|part| !part.is_empty()));
        let source_label = file.map(|file| format!("{file}:{}", stack_frame.line));
        let with_line = |name: &str| {
            if stack_frame.line == 0 {
                name.to_owned()
            } else {
                format!("{name}:{}", stack_frame.line)
            }
        };
        let label = with_line(&stack_frame.name);
        let method = if compact && self.session.read(cx).adapter().as_ref() == dap::JAVA_JDT {
            let offset = stack_frame
                .name
                .split('(')
                .next()
                .and_then(|prefix| prefix.rfind('.'))
                .map_or(0, |dot| dot + 1);
            with_line(stack_frame.name.get(offset..).unwrap_or(&stack_frame.name))
        } else {
            label.clone()
        };
        let detail = Self::abs_path_from_stack_frame(stack_frame)
            .map(|path| format!("{}:{}", path.display(), stack_frame.line))
            .or_else(|| source_label.clone());
        let current = self.displayed_for.is_some_and(|(thread, _)| {
            self.session.read(cx).active_snapshot_index().is_none()
                && self.session.read(cx).top_step_in_frame(thread) == Some(stack_frame)
        });
        let frame_key = format!("{:?}-{ix}", self.displayed_for);

        let supports_frame_restart = self
            .session
            .read(cx)
            .capabilities()
            .supports_restart_frame
            .unwrap_or_default();

        let should_deemphasize = matches!(
            stack_frame.presentation_hint,
            Some(
                dap::StackFramePresentationHint::Subtle
                    | dap::StackFramePresentationHint::Deemphasize
            )
        );
        h_flex()
            .rounded_sm()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .group("")
            .id((
                gpui::ElementId::from(("stack-frame", stack_frame.id)),
                frame_key.clone(),
            ))
            .role(Role::ListBoxOption)
            .aria_label(label.clone())
            .when_some(detail.clone(), |row, value| row.aria_description(value))
            .px_1()
            .py_0p5()
            .when(is_selected_frame, |this| {
                this.bg(cx.theme().colors().ghost_element_selected)
                    .aria_active_descendant()
            })
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_ix(Some(ix), cx);
                this.activate_selected_entry(window, cx);
            }))
            .hover(|style| style.bg(cx.theme().colors().element_hover).cursor_pointer())
            .child(
                Icon::new(if current {
                    IconName::ArrowRight
                } else {
                    IconName::Code
                })
                .size(IconSize::Small)
                .color(if current { Color::Accent } else { Color::Muted }),
            )
            .child(
                div().min_w_0().flex_1().overflow_hidden().child(
                    Label::new(method)
                        .size(LabelSize::Small)
                        .truncate_middle()
                        .when(should_deemphasize, |this| this.color(Color::Muted)),
                ),
            )
            .when_some(file.filter(|_| !compact), |this, file| {
                this.child(
                    div().max_w(relative(0.36)).overflow_hidden().child(
                        Label::new(file.to_owned())
                            .size(LabelSize::Small)
                            .truncate_middle()
                            .color(Color::Muted),
                    ),
                )
            })
            .tooltip(move |_, cx| {
                Tooltip::with_meta(label.clone(), None, detail.clone().unwrap_or_default(), cx)
            })
            .when(
                supports_frame_restart
                    && stack_frame.can_restart.unwrap_or(true)
                    && self.session.read(cx).active_snapshot_index().is_none(),
                |this| {
                    this.child(
                        h_flex()
                            .id(("restart-stack-frame", stack_frame.id))
                            .visible_on_hover("")
                            .absolute()
                            .right_2()
                            .overflow_hidden()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().colors().element_selected)
                            .bg(cx.theme().colors().element_background)
                            .hover(|style| {
                                style
                                    .bg(cx.theme().colors().ghost_element_hover)
                                    .cursor_pointer()
                            })
                            .child(
                                IconButton::new(
                                    (
                                        gpui::ElementId::from((
                                            "restart-stack-frame",
                                            stack_frame.id,
                                        )),
                                        frame_key,
                                    ),
                                    IconName::RotateCcw,
                                )
                                .aria_label(ui::t("Restart Stack Frame"))
                                .icon_size(IconSize::Small)
                                .on_click(cx.listener({
                                    let frame = stack_frame.clone();
                                    move |this, _, _window, cx| {
                                        cx.stop_propagation();
                                        this.restart_stack_frame(&frame, cx);
                                    }
                                }))
                                .tooltip(move |window, cx| {
                                    Tooltip::text(ui::t("Restart Stack Frame"))(window, cx)
                                }),
                            ),
                    )
                },
            )
            .into_any()
    }

    pub(crate) fn expand_collapsed_entry(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(StackFrameEntry::Collapsed(stack_frames)) = self.entries.get_mut(ix) else {
            return;
        };
        let entries = std::mem::take(stack_frames)
            .into_iter()
            .map(StackFrameEntry::Normal);
        let entries_len = entries.len();
        self.entries.splice(ix..ix + 1, entries);
        let (Ok(filtered_indices_start) | Err(filtered_indices_start)) =
            self.filter_entries_indices.binary_search(&ix);

        for idx in &mut self.filter_entries_indices[filtered_indices_start..] {
            *idx += entries_len - 1;
        }

        self.selected_ix = Some(ix);
        self.list_state.reset(self.visible_len());
        cx.emit(StackFrameListEvent::BuiltEntries);
        cx.notify();
    }

    fn render_collapsed_entry(
        &self,
        ix: usize,
        stack_frames: &[dap::StackFrame],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(first_stack_frame) = stack_frames.first() else {
            return div().into_any_element();
        };
        let is_selected = Some(ix) == self.selected_ix;

        h_flex()
            .rounded_md()
            .justify_between()
            .w_full()
            .group("")
            .id(("stack-frame", first_stack_frame.id))
            .p_1()
            .when(is_selected, |this| {
                this.bg(cx.theme().colors().element_hover)
            })
            .on_any_mouse_down(|_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected_ix = Some(ix);
                this.activate_selected_entry(window, cx);
            }))
            .hover(|style| style.bg(cx.theme().colors().element_hover).cursor_pointer())
            .child(
                v_flex()
                    .text_ui_sm(cx)
                    .truncate()
                    .text_color(cx.theme().colors().text_muted)
                    .child(format!(
                        "{}{}",
                        ui::t("Show {count} more frames")
                            .replace("{count}", &stack_frames.len().to_string()),
                        first_stack_frame
                            .source
                            .as_ref()
                            .and_then(|source| source.origin.as_ref())
                            .map_or(String::new(), |origin| format!(": {}", origin))
                    )),
            )
            .into_any()
    }

    fn visible_len(&self) -> usize {
        match self.list_filter {
            StackFrameFilter::All => self.entries.len(),
            StackFrameFilter::OnlyUserFrames => self.filter_entries_indices.len(),
        }
    }

    fn visible_index(&self, entry: usize) -> Option<usize> {
        match self.list_filter {
            StackFrameFilter::All => (entry < self.entries.len()).then_some(entry),
            StackFrameFilter::OnlyUserFrames => {
                self.filter_entries_indices.binary_search(&entry).ok()
            }
        }
    }

    fn visible_entry(&self, row: usize) -> Option<(usize, &StackFrameEntry)> {
        let index = match self.list_filter {
            StackFrameFilter::All => row,
            StackFrameFilter::OnlyUserFrames => *self.filter_entries_indices.get(row)?,
        };
        Some((index, self.entries.get(index)?))
    }

    fn render_entry(&self, row: usize, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some((index, entry)) = self.visible_entry(row) else {
            return div().into_any_element();
        };
        match entry {
            StackFrameEntry::Label(frame) => self.render_label_entry(frame, cx),
            StackFrameEntry::Normal(frame) => self.render_normal_entry(index, frame, compact, cx),
            StackFrameEntry::Collapsed(frames) => self.render_collapsed_entry(index, frames, cx),
        }
    }

    fn select_ix(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected_ix = ix;
        cx.notify();
    }

    fn move_selection(&mut self, forward: bool, from_edge: bool, cx: &mut Context<Self>) {
        let count = self.visible_len();
        let current = self.selected_ix.and_then(|index| self.visible_index(index));
        let start = match (current, forward, from_edge) {
            (Some(row), true, false) => row + 1,
            (Some(row), false, false) => row,
            (_, true, _) => 0,
            (_, false, _) => count,
        };
        let selection = (0..count).find_map(|offset| {
            let row = if forward {
                (start + offset) % count
            } else {
                (start + count - 1 - offset) % count
            };
            let (index, entry) = self.visible_entry(row)?;
            (!matches!(entry, StackFrameEntry::Label(_))).then_some((row, index))
        });
        if let Some((row, index)) = selection {
            self.list_state.scroll_to_reveal_item(row);
            self.select_ix(Some(index), cx);
        }
    }

    fn activate_selected_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_ix else {
            return;
        };
        let Some(entry) = self.entries.get_mut(ix) else {
            return;
        };
        match entry {
            StackFrameEntry::Normal(stack_frame) => {
                let stack_frame = stack_frame.clone();
                self.go_to_stack_frame_inner(stack_frame, false, window, cx)
                    .detach_and_log_err(cx)
            }
            StackFrameEntry::Label(_) => {
                debug_panic!("You should not be able to select a label stack frame")
            }
            StackFrameEntry::Collapsed(_) => self.expand_collapsed_entry(ix, cx),
        }
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_selected_entry(window, cx);
    }

    pub(crate) fn toggle_frame_filter(
        &mut self,
        thread_status: Option<ThreadStatus>,
        cx: &mut Context<Self>,
    ) {
        self.list_filter = match self.list_filter {
            StackFrameFilter::All => StackFrameFilter::OnlyUserFrames,
            StackFrameFilter::OnlyUserFrames => StackFrameFilter::All,
        };

        if let Some(database_id) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.database_id())
            .ok()
            .flatten()
        {
            let key = stack_frame_filter_key(&self.session.read(cx).adapter(), database_id);
            let kvp = KeyValueStore::global(cx);
            let filter: String = self.list_filter.into();
            cx.background_spawn(async move { kvp.write_kvp(key, filter).await })
                .detach();
        }

        if let Some(ThreadStatus::Stopped) = thread_status {
            self.list_state.reset(self.visible_len());
            if let Some(row) = self.selected_ix.and_then(|index| self.visible_index(index)) {
                self.list_state.scroll_to_reveal_item(row);
            } else {
                self.selected_ix = None;
            }
            cx.emit(StackFrameListEvent::BuiltEntries);
            cx.notify();
        }
    }

    fn render_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let state = self.list_state.clone();
        div()
            .id("debug-frames")
            .role(Role::ListBox)
            .aria_label(ui::t("Frames"))
            .p_1()
            .size_full()
            .child(gpui::container_query(move |size, window, _| {
                let compact = size.width < rems(19.) * window.rem_size();
                list(state, move |row, _, cx| {
                    view.update(cx, |this, cx| this.render_entry(row, compact, cx))
                })
                .size_full()
            }))
    }

    pub(crate) fn render_control_strip(&self) -> AnyElement {
        let tooltip_title = match self.list_filter {
            StackFrameFilter::All => ui::t("Show stack frames from your project"),
            StackFrameFilter::OnlyUserFrames => ui::t("Show all stack frames"),
        };

        h_flex()
            .child(
                IconButton::toolbar(
                    "filter-by-visible-worktree-stack-frame-list",
                    IconName::Filter,
                    tooltip_title,
                )
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(tooltip_title, &ToggleUserFrames, cx)
                })
                .toggle_state(self.list_filter == StackFrameFilter::OnlyUserFrames)
                .icon_size(IconSize::Small)
                .on_click(|_, window, cx| {
                    window.dispatch_action(ToggleUserFrames.boxed_clone(), cx)
                }),
            )
            .into_any_element()
    }
}

impl Render for StackFrameList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self.session.read(cx);
        let thread = self
            .state
            .upgrade()
            .and_then(|state| state.read(cx).thread_id);
        let historical = session.active_snapshot_index().is_some();
        let paused = !session.is_terminated()
            && !session.process_exited()
            && (historical
                || thread
                    .is_some_and(|thread| session.thread_status(thread) == ThreadStatus::Stopped));
        let ready = self.displayed_for.is_some_and(|(owner, generation)| {
            Some(owner) == thread && generation == session.pause_generation()
        });
        let show_frames = paused && ready && self.visible_len() > 0;
        let (icon, color, message) = if let Some(code) = session.process_exit_code() {
            let (icon, color) = if code == 0 {
                (IconName::Check, Color::Success)
            } else {
                (IconName::XCircle, Color::Error)
            };
            (
                icon,
                color,
                ui::t("Exited with code {code}").replace("{code}", &code.to_string()),
            )
        } else if session.process_exited()
            && session.end_reason() != Some(SessionEndReason::StopRequested)
        {
            (
                IconName::Stop,
                Color::Muted,
                ui::t("Process exited").to_owned(),
            )
        } else if let Some(reason) = session.end_reason() {
            let message = match reason {
                SessionEndReason::StopRequested => ui::t("Stopped by user"),
                SessionEndReason::StartCancelled => ui::t("Cancelled"),
                SessionEndReason::AdapterTerminated => ui::t("Debug session ended"),
            };
            (IconName::Stop, Color::Muted, message.to_owned())
        } else if historical {
            (
                IconName::HistoryRerun,
                Color::Muted,
                ui::t("Session History").to_owned(),
            )
        } else if paused {
            match session.pause_reason() {
                Some(
                    StoppedEventReason::Breakpoint
                    | StoppedEventReason::DataBreakpoint
                    | StoppedEventReason::FunctionBreakpoint
                    | StoppedEventReason::InstructionBreakpoint,
                ) => (
                    IconName::DebugBreakpoint,
                    Color::Error,
                    ui::t("Paused at breakpoint").to_owned(),
                ),
                Some(StoppedEventReason::Exception) => (
                    IconName::Warning,
                    Color::Error,
                    ui::t("Paused on exception").to_owned(),
                ),
                Some(StoppedEventReason::Entry) => (
                    IconName::DebugPause,
                    Color::Accent,
                    ui::t("Paused on entry").to_owned(),
                ),
                _ => (
                    IconName::DebugPause,
                    Color::Accent,
                    ui::t("Paused").to_owned(),
                ),
            }
        } else if !session.is_started() && session.process_id().is_none() {
            (
                IconName::Debug,
                Color::Muted,
                ui::t("Starting debugger…").to_owned(),
            )
        } else {
            (
                IconName::PlayFilled,
                Color::Success,
                ui::t("Program is running").to_owned(),
            )
        };
        let process = session.process_id().map(|pid| format!("PID {pid}"));
        let description = process
            .as_ref()
            .map_or_else(|| message.clone(), |pid| format!("{message} · {pid}"));
        let empty = if !ready {
            ui::t("Waiting for frames…")
        } else if self.entries.is_empty() {
            ui::t("No stack frames")
        } else {
            ui::t("No project frames")
        };
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .child(
                h_flex()
                    .id("debug-session-status")
                    .debug_selector(|| "debug-session-status".into())
                    .role(Role::Status)
                    .aria_label(description.clone())
                    .tooltip(Tooltip::text(description))
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .flex_wrap()
                    .justify_between()
                    .gap_x_1p5()
                    .overflow_hidden()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .max_w_full()
                            .gap_1p5()
                            .child(Icon::new(icon).size(IconSize::Small).color(color))
                            .child(Label::new(message).size(LabelSize::Small).truncate()),
                    )
                    .when_some(process, |row, pid| {
                        row.child(
                            Label::new(pid)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .buffer_font(cx),
                        )
                    }),
            )
            .on_action(
                cx.listener(|list, _: &menu::SelectNext, _, cx| {
                    list.move_selection(true, false, cx)
                }),
            )
            .on_action(cx.listener(|list, _: &menu::SelectPrevious, _, cx| {
                list.move_selection(false, false, cx)
            }))
            .on_action(
                cx.listener(|list, _: &menu::SelectFirst, _, cx| {
                    list.move_selection(true, true, cx)
                }),
            )
            .on_action(
                cx.listener(|list, _: &menu::SelectLast, _, cx| {
                    list.move_selection(false, true, cx)
                }),
            )
            .on_action(cx.listener(Self::confirm))
            .when_some(
                self.error.clone().filter(|_| paused && ready),
                |el, error| {
                    el.child(
                        h_flex()
                            .bg(cx.theme().status().warning_background)
                            .border_b_1()
                            .border_color(cx.theme().status().warning_border)
                            .pl_1()
                            .child(Icon::new(IconName::Warning).color(Color::Warning))
                            .gap_2()
                            .child(
                                Label::new(error)
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            ),
                    )
                },
            )
            .when(show_frames, |el| {
                el.child(
                    div()
                        .min_h_0()
                        .flex_1()
                        .w_full()
                        .child(self.render_list(cx))
                        .vertical_scrollbar_for(&self.list_state, window, cx),
                )
            })
            .when(paused && !show_frames && self.error.is_none(), |el| {
                el.child(
                    div()
                        .px_2()
                        .py_1()
                        .child(Label::new(empty).size(LabelSize::Small).color(Color::Muted)),
                )
            })
    }
}

impl Focusable for StackFrameList {
    fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<StackFrameListEvent> for StackFrameList {}
