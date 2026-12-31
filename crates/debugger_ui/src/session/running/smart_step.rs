use std::ops::Range;

use collections::HashMap;
use dap::{StackFrameId, StepInTarget, debugger_settings::DebuggerSettings};
use editor::{Anchor, Editor, HighlightKey, MultiBufferSnapshot, NavigationOverlayKey};
use gpui::{
    App, Bounds, Context, DismissEvent, Entity, FocusHandle, Focusable, Pixels, Subscription, Task,
    WeakEntity, WeakFocusHandle, Window, anchored, point, px, size,
};
use language::{Buffer, BufferEvent};
use project::debugger::{
    breakpoint_store::BreakpointStore,
    session::{Session, StepInSelection, ThreadId, ThreadStatus},
};
use settings::Settings;
use text::{Bias, PointUtf16, Unclipped};
use ui::ContextMenu;
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

use super::{RunningState, StackFrameList};

const STEP_HIGHLIGHT: HighlightKey =
    HighlightKey::NavigationOverlay(NavigationOverlayKey::unique::<StepInSelection>());

#[derive(Clone, Copy, PartialEq)]
enum StepMode {
    Automatic,
    Explicit,
}

pub(super) struct StepRequest {
    generation: u64,
    frame: StackFrameId,
    _task: Task<()>,
}

pub(super) struct StepMenu {
    pub(super) menu: Entity<ContextMenu>,
    selection: StepInSelection,
    previous: Option<WeakFocusHandle>,
    focus: FocusHandle,
    preview: Option<StepPreview>,
    _dismiss: Subscription,
    _source_changed: Option<Subscription>,
}

impl StepMenu {
    pub(super) fn placement(&self, window: &Window) -> gpui::Anchored {
        if let Some(line) = self.preview.as_ref().and_then(|preview| preview.line) {
            anchored().attach(line, gpui::Anchor::BottomLeft)
        } else {
            let viewport = window.viewport_size();
            anchored().position(point(
                viewport.width * 0.5 - px(130.),
                viewport.height * 0.32,
            ))
        }
    }
}

struct StepPreview {
    editor: WeakEntity<Editor>,
    line: Option<Bounds<Pixels>>,
    ranges: Vec<Option<Range<Anchor>>>,
    horizontal_scroll: Option<(f64, f64)>,
    _selection_changed: Subscription,
}

impl StepPreview {
    fn range(&self, selected: Option<usize>) -> Option<&Range<Anchor>> {
        // The menu header occupies row zero and is never a target.
        self.ranges.get(selected?.checked_sub(1)?)?.as_ref()
    }

    fn reveal(&mut self, selected: Option<usize>, window: &mut Window, cx: &mut App) {
        self.show(selected, cx);
        let Some(range) = self.range(selected).cloned() else {
            return;
        };
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        editor.update(cx, |editor, cx| {
            let Some(bounds) = editor.last_bounds().copied() else {
                return;
            };
            let snapshot = editor.snapshot(window, cx);
            let (Some(start), Some(end)) = (
                editor.to_pixel_point(range.start, &snapshot, window, cx),
                editor.to_pixel_point(range.end, &snapshot, window, cx),
            ) else {
                return;
            };
            if start.y != end.y || start.y < px(0.) || start.y >= bounds.size.height {
                return;
            }
            let style = editor.style(cx);
            let font = window.text_system().resolve_font(&style.text.font());
            let font_size = style.text.font_size.to_pixels(window.rem_size());
            let em = window.text_system().em_layout_width(font, font_size);
            let gutter = snapshot.gutter_dimensions(font, font_size, style, window, cx);
            let viewport = bounds.size.width - gutter.full_width() - em * 2.;
            if em <= px(0.) || viewport <= px(0.) {
                return;
            }
            let mut position = snapshot.scroll_position();
            let left = em * position.x as f32;
            let right = left + viewport;
            if start.x >= left && end.x <= right {
                return;
            }
            // Horizontal autoscroll normally follows the caret. A call preview
            // must keep both the caret and the user's selection untouched.
            let next = if start.x < left || end.x - start.x > viewport {
                (start.x - em).max(px(0.))
            } else {
                end.x - viewport
            };
            let original = self
                .horizontal_scroll
                .map_or(position.x, |(original, _)| original);
            position.x = f64::from(next) / f64::from(em);
            editor.set_scroll_position(position, window, cx);
            self.horizontal_scroll = Some((original, editor.scroll_position(cx).x));
        });
    }

    fn restore(&self, window: &mut Window, cx: &mut App) {
        if let Some((original, applied)) = self.horizontal_scroll
            && let Some(editor) = self.editor.upgrade()
        {
            editor.update(cx, |editor, cx| {
                let mut position = editor.scroll_position(cx);
                if (position.x - applied).abs() < 0.01 {
                    position.x = original;
                    editor.set_scroll_position(position, window, cx);
                }
            });
        }
    }

    fn show(&self, selected: Option<usize>, cx: &mut App) {
        let range = self.range(selected);
        if let Some(editor) = self.editor.upgrade() {
            editor.update(cx, |editor, cx| {
                if let Some(range) = range {
                    editor.highlight_background(
                        STEP_HIGHLIGHT,
                        std::slice::from_ref(range),
                        |_, theme| theme.colors().search_match_background,
                        cx,
                    );
                } else {
                    editor.clear_background_highlights(STEP_HIGHLIGHT, cx);
                }
            });
        }
    }
}

fn source_range(snapshot: &MultiBufferSnapshot, target: &StepInTarget) -> Option<Range<Anchor>> {
    let position = |line: u64, column: u64| {
        Some(PointUtf16::new(
            u32::try_from(line.checked_sub(1)?).ok()?,
            u32::try_from(column.checked_sub(1)?).ok()?,
        ))
    };
    let line = target.line?;
    let start = position(line, target.column?)?;
    // Some adapters provide both columns but omit the end line for single-line calls.
    let end = position(target.end_line.unwrap_or(line), target.end_column?)?;
    // Clipping a malformed or half-surrogate position can highlight a different call.
    if start >= end
        || snapshot.clip_point_utf16(Unclipped(start), Bias::Left) != start
        || snapshot.clip_point_utf16(Unclipped(end), Bias::Right) != end
    {
        return None;
    }
    Some(snapshot.anchor_after(start)..snapshot.anchor_before(end))
}

fn target_labels(targets: &[(usize, &StepInTarget)]) -> Vec<String> {
    let mut counts = HashMap::default();
    let labels = targets
        .iter()
        .map(|(_, target)| {
            let label = match (target.line, target.column) {
                (Some(line), Some(column)) if line > 0 && column > 0 => {
                    format!("{line}:{column}  ·  {}", target.label)
                }
                (Some(line), _) if line > 0 => format!("{line}  ·  {}", target.label),
                _ => target.label.clone(),
            };
            *counts.entry(label.clone()).or_insert(0) += 1;
            label
        })
        .collect::<Vec<_>>();
    labels
        .into_iter()
        .enumerate()
        .map(|(row, label)| {
            if counts.get(&label).is_some_and(|count| *count > 1) || label.trim().is_empty() {
                format!("#{}  ·  {label}", row + 1)
            } else {
                label
            }
        })
        .collect()
}

impl RunningState {
    pub(super) fn active_step_session(&self, cx: &Context<Self>) -> bool {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<crate::DebugPanel>(cx))
            .and_then(|panel| panel.read(cx).active_session())
            .is_some_and(|session| session.read(cx).running_state().entity_id() == cx.entity_id())
    }

    fn selection_current(&self, selection: &StepInSelection, cx: &Context<Self>) -> bool {
        selection.is_current(
            &self.session,
            self.thread_id,
            self.selected_stack_frame_id(cx),
            cx,
        ) && self.active_step_session(cx)
    }

    pub(super) fn check_step_into(
        &mut self,
        session: Entity<Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = session.read(cx);
        if self.step_request.as_ref().is_some_and(|request| {
            session.is_terminated()
                || session.active_snapshot_index().is_some()
                || session.pause_generation() != request.generation
                || self.thread_status(cx) != Some(ThreadStatus::Stopped)
                || self.selected_stack_frame_id(cx) != Some(request.frame)
        }) || self
            .step_menu
            .as_ref()
            .is_some_and(|menu| !self.selection_current(&menu.selection, cx))
        {
            self.cancel_step_into(window, cx);
        }
    }

    pub(super) fn clear_step_highlight(&self, cx: &mut App) {
        if let Some(preview) = self
            .step_menu
            .as_ref()
            .and_then(|menu| menu.preview.as_ref())
        {
            preview.show(None, cx);
        }
    }

    pub(crate) fn cancel_step_into(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step_request = None;
        self.clear_step_highlight(cx);
        if let Some(menu) = self.step_menu.take() {
            if let Some(preview) = &menu.preview {
                preview.restore(window, cx);
            }
            if menu.focus.is_focused(window) {
                if let Some(previous) = menu
                    .previous
                    .and_then(|focus| focus.upgrade())
                    .filter(|focus| focus.is_rendered(window))
                {
                    previous.focus(window, cx);
                } else if self.focus_handle.is_rendered(window) {
                    self.focus_handle.focus(window, cx);
                }
            }
            cx.notify();
        }
    }

    #[cfg(any(test, all(feature = "test-support", target_os = "macos")))]
    pub fn step_into_menu(&self) -> Option<Entity<ContextMenu>> {
        self.step_menu.as_ref().map(|choice| choice.menu.clone())
    }

    pub(super) fn step_feedback(&self, message: &'static str, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                workspace.show_toast(
                    Toast::new(NotificationId::unique::<StepInSelection>(), message),
                    cx,
                );
            });
        }
    }

    pub(super) fn step_into_failed(
        &self,
        thread: ThreadId,
        frame: StackFrameId,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.session.read(cx).pause_generation() == generation
            && self.thread_id == Some(thread)
            && self.selected_stack_frame_id(cx) == Some(frame)
            && self.active_step_session(cx)
        {
            self.step_feedback(ui::t("Could not step into the selected call"), cx);
        }
    }

    pub(crate) fn step_into(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request_step_into(StepMode::Automatic, window, cx);
    }

    pub(crate) fn smart_step_into(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request_step_into(StepMode::Explicit, window, cx);
    }

    fn request_step_into(&mut self, mode: StepMode, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_step_into(window, cx);
        if !self.active_step_session(cx) {
            return;
        }
        let session = self.session.read(cx);
        let Some(thread) = self.thread_id.filter(|thread| {
            !session.is_terminated()
                && session.active_snapshot_index().is_none()
                && session.thread_status(*thread) == ThreadStatus::Stopped
        }) else {
            if mode == StepMode::Explicit {
                self.step_feedback(ui::t("Smart Step Into needs a paused stack frame"), cx);
            }
            return;
        };
        if session.capabilities().supports_step_in_targets_request != Some(true) {
            match mode {
                StepMode::Automatic => self.step_in(cx),
                StepMode::Explicit => {
                    self.step_feedback(ui::t("This debugger does not support Smart Step Into"), cx)
                }
            }
            return;
        }
        let frame = self.selected_stack_frame_id(cx).filter(|id| {
            session.top_step_in_frame(thread).is_some_and(|top| {
                top.id == *id
                    && (mode == StepMode::Automatic || top.line > 0 && top.source.is_some())
            })
        });
        let Some(frame) = frame else {
            match mode {
                StepMode::Automatic => self.step_in(cx),
                StepMode::Explicit => {
                    self.step_feedback(ui::t("Smart Step Into needs a paused stack frame"), cx)
                }
            }
            return;
        };
        let generation = session.pause_generation();
        let Some(request) = self
            .session
            .update(cx, |session, cx| session.step_in_targets(thread, frame, cx))
        else {
            if mode == StepMode::Explicit {
                self.step_feedback(ui::t("Smart Step Into needs a paused stack frame"), cx);
            }
            return;
        };
        let source = self.step_source(cx);
        let source_focus = source
            .as_ref()
            .map(|(editor, _)| editor.focus_handle(cx))
            .filter(|focus| focus.is_focused(window));
        let source_changed = source.map(|(_, buffer)| {
            cx.subscribe_in(&buffer, window, |this, _, event, window, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::Reloaded
                        | BufferEvent::FileHandleChanged
                ) {
                    this.cancel_step_into(window, cx);
                }
            })
        });
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                workspace.dismiss_toast(&NotificationId::unique::<StepInSelection>(), cx);
            });
        }
        let task = cx.spawn_in(window, async move |running, cx| {
            let result = request.await;
            running
                .update_in(cx, |this, window, cx| {
                    this.step_request = None;
                    if this.session.read(cx).pause_generation() != generation
                        || this.thread_id != Some(thread)
                        || this.selected_stack_frame_id(cx) != Some(frame)
                        || source_focus.is_some_and(|focus| !focus.is_focused(window))
                        || Workspace::for_window(window, cx).is_none_or(|workspace| {
                            workspace.entity_id() != this.workspace.entity_id()
                        })
                        || !this.active_step_session(cx)
                    {
                        return;
                    }
                    let Ok(selection) = result else {
                        this.step_feedback(ui::t("Could not load step-in targets"), cx);
                        return;
                    };
                    if !this.selection_current(&selection, cx) {
                        return;
                    }
                    match selection.targets().len() {
                        0 if mode == StepMode::Automatic => this.step_in(cx),
                        0 => this.step_feedback(ui::t("No calls to step into here"), cx),
                        1 => this.step_to(&selection, 0, cx),
                        _ => this.choose_call(selection, mode, source_changed, window, cx),
                    }
                })
                .log_err();
        });
        self.step_request = Some(StepRequest {
            generation,
            frame,
            _task: task,
        });
    }

    fn step_to(&self, selection: &StepInSelection, index: usize, cx: &mut Context<Self>) {
        if self.selection_current(selection, cx) {
            let granularity = DebuggerSettings::get_global(cx).stepping_granularity;
            self.session.update(cx, |state, cx| {
                state.step_in_selected(selection, index, granularity, cx)
            });
        }
    }

    fn choose_call(
        &mut self,
        selection: StepInSelection,
        mode: StepMode,
        source_changed: Option<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let previous = window.focused(cx).map(|focus| focus.downgrade());
        workspace.update(cx, |workspace, cx| {
            workspace.reveal_panel::<crate::DebugPanel>(window, cx);
        });
        let running = cx.weak_entity();
        let mut targets = selection.targets().iter().enumerate().collect::<Vec<_>>();
        if mode == StepMode::Explicit {
            targets.sort_by_key(|(_, target)| {
                (
                    target.line.unwrap_or(u64::MAX),
                    target.column.unwrap_or(u64::MAX),
                )
            });
        }
        let menu = ContextMenu::build(window, cx, |menu, _, menu_cx| {
            let id = menu_cx.entity_id();
            let mut menu = menu.header(match mode {
                StepMode::Automatic => ui::t("Step Into"),
                StepMode::Explicit => ui::t("Smart Step Into"),
            });
            for (&(index, _), label) in targets.iter().zip(target_labels(&targets)) {
                let running = running.clone();
                menu = menu.entry(label, None, move |window, cx| {
                    if let Some(running) = running.upgrade() {
                        running.update(cx, |running, cx| {
                            if let Some(picker) = &running.step_menu
                                && picker.menu.entity_id() == id
                            {
                                running.step_to(&picker.selection, index, cx);
                                running.cancel_step_into(window, cx);
                            }
                        });
                    }
                });
            }
            menu
        });
        let focus = menu.focus_handle(cx);
        let dismiss = cx.subscribe_in(
            &menu,
            window,
            |running, menu, _: &DismissEvent, window, cx| {
                if running
                    .step_menu
                    .as_ref()
                    .is_some_and(|picker| &picker.menu == menu)
                {
                    running.cancel_step_into(window, cx);
                }
            },
        );
        menu.update(cx, |menu, cx| menu.select_toggled_or_first(window, cx));
        let preview = self.step_preview(&menu, &targets, window, cx);
        focus.focus(window, cx);
        self.step_menu = Some(StepMenu {
            menu,
            selection,
            previous,
            focus,
            preview,
            _dismiss: dismiss,
            _source_changed: source_changed,
        });
        cx.notify();
    }

    fn step_source(&self, cx: &App) -> Option<(Entity<Editor>, Entity<Buffer>)> {
        let workspace = self.workspace.upgrade()?;
        let editor = workspace.read(cx).active_item_as::<Editor>(cx)?;
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        let frame = self.session.read(cx).top_step_in_frame(self.thread_id?)?;
        if frame.id != self.selected_stack_frame_id(cx)?
            || buffer.read(cx).is_dirty()
            || BreakpointStore::abs_path_from_buffer(&buffer, cx)?
                != StackFrameList::abs_path_from_stack_frame(frame)?
        {
            return None;
        }
        Some((editor, buffer))
    }

    fn step_preview(
        &self,
        menu: &Entity<ContextMenu>,
        targets: &[(usize, &StepInTarget)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<StepPreview> {
        let (editor, _) = self.step_source(cx)?;
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let ranges = targets
            .iter()
            .map(|(_, target)| source_range(&snapshot, target))
            .collect::<Vec<_>>();
        let first = ranges.iter().flatten().next()?.start;
        let line = editor.update(cx, |editor, cx| {
            let bounds = *editor.last_bounds()?;
            let snapshot = editor.snapshot(window, cx);
            let mut position =
                bounds.origin + editor.to_pixel_point(first, &snapshot, window, cx)?;
            let style = editor.style(cx);
            let font = window.text_system().resolve_font(&style.text.font());
            let font_size = style.text.font_size.to_pixels(window.rem_size());
            let line_height = style.text.line_height_in_pixels(window.rem_size());
            let gutter = snapshot.gutter_dimensions(font, font_size, style, window, cx);
            let scroll = window.text_system().em_layout_width(font, font_size)
                * snapshot.scroll_position().x as f32;
            position.x += gutter.width + gutter.margin - scroll;
            bounds
                .contains(&position)
                .then(|| Bounds::new(position, size(px(0.), line_height)))
        });
        let selection_changed = cx.observe_in(menu, window, |this, menu, window, cx| {
            if let Some(picker) = &mut this.step_menu
                && picker.menu == menu
                && let Some(preview) = &mut picker.preview
            {
                preview.reveal(menu.read(cx).selected_index(), window, cx);
            }
        });
        let mut preview = StepPreview {
            editor: editor.downgrade(),
            line,
            ranges,
            horizontal_scroll: None,
            _selection_changed: selection_changed,
        };
        preview.reveal(menu.read(cx).selected_index(), window, cx);
        Some(preview)
    }
}
