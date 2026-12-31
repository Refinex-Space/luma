mod impact;
mod signature;

use signature::{SignatureChanged, SignatureEditor};

use anyhow::Result;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ListAlignment,
    ListState, Role, ScrollHandle, Subscription, Task, list,
};
use project::{
    Project,
    java_refactoring::{JavaOperation, JavaPreview, PreviewFile, RelatedTests, Step},
};
use std::{collections::BTreeSet, ops::Range};
use ui::{
    Checkbox, KeyBinding, ModalFooter, ModalHeader, TintColor, Tooltip, WithScrollbar, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Workspace};

pub(crate) fn register_actions(editor: &Entity<crate::Editor>, window: &mut Window) {
    use crate::{actions, element::register_action};
    register_action(
        editor,
        window,
        |editor, _: &actions::Refactor, window, cx| {
            editor.java_refactor(None, window, cx);
        },
    );
    macro_rules! register {
        ($($operation:ident),+ $(,)?) => {
            $(register_action(editor, window, |editor, _: &actions::$operation, window, cx| {
                editor.java_refactor(Some(JavaOperation::$operation), window, cx);
            });)+
        };
    }
    register!(
        Generate,
        ExtractMethod,
        IntroduceVariable,
        IntroduceField,
        IntroduceConstant,
        Inline,
        ChangeSignature,
        Move
    );
}

pub(crate) fn show(
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    request: Task<Result<Step>>,
    window: &mut Window,
    cx: &mut App,
) {
    show_operation(workspace, project, None, request, window, cx);
}

pub(crate) fn show_operation(
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    operation: Option<JavaOperation>,
    request: Task<Result<Step>>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            if workspace.has_active_modal(window, cx)
                || workspace.persistence_suspended()
                || workspace.multi_workspace().is_some_and(|owner| {
                    owner.upgrade().is_none_or(|owner| {
                        owner.read(cx).workspace().entity_id() != cx.entity_id()
                    })
                })
            {
                return;
            }
            let owner = cx.entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                let git = project.read(cx).git_store().clone();
                let mut subscriptions = vec![
                    cx.subscribe(
                        &owner,
                        |this: &mut Refactoring, _, event: &workspace::Event, cx| {
                            if matches!(event, workspace::Event::ItemRemoved { .. }) {
                                this.check_open_targets(cx);
                            }
                        },
                    ),
                    cx.subscribe(
                        &project,
                        |this: &mut Refactoring, _, _: &project::Event, cx| this.revalidate(cx),
                    ),
                    cx.observe(&project, |this: &mut Refactoring, _, cx| {
                        this.revalidate(cx)
                    }),
                    cx.subscribe(
                        &git,
                        |this: &mut Refactoring, _, _: &project::git_store::GitStoreEvent, cx| {
                            this.revalidate(cx)
                        },
                    ),
                ];
                if let Some(trust) =
                    project::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
                {
                    subscriptions.push(cx.subscribe(
                        &trust,
                        |this: &mut Refactoring,
                         _,
                         _: &project::trusted_worktrees::TrustedWorktreesEvent,
                         cx| this.revalidate(cx),
                    ));
                }
                let mut dialog = Refactoring {
                    _subscriptions: subscriptions,
                    workspace: owner.downgrade(),
                    open_targets: BTreeSet::new(),
                    invalid: None,
                    tests: None,
                    operation,
                    project,
                    focus: cx.focus_handle(),
                    step: None,
                    pending: None,
                    saving: false,
                    error: None,
                    signature: None,
                    fields: Vec::new(),
                    field_scroll: ScrollHandle::new(),
                    selected: BTreeSet::new(),
                    cursor: 0,
                    rows: ListState::new(0, ListAlignment::Top, px(80.)),
                    blocks: Vec::new(),
                    impact: impact::Impact::new(cx),
                };
                dialog.load(request, window, cx);
                dialog
            });
        });
    });
}

pub fn preview_ready(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<Refactoring>(cx)
        .is_some_and(|modal| modal.read(cx).can_apply())
}

pub fn form_ready(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<Refactoring>(cx)
        .is_some_and(|modal| {
            let view = modal.read(cx);
            view.pending.is_none() && matches!(&view.step, Some(Step::Input(..)))
        })
}

#[cfg(feature = "test-support")]
pub fn preview_test_count(workspace: &Workspace, cx: &App) -> Option<usize> {
    let view = workspace.active_modal::<Refactoring>(cx)?;
    view.read(cx).impact.test_count()
}

#[cfg(feature = "test-support")]
pub fn stale_preview(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<Refactoring>(cx)
        .is_some_and(|view| {
            let dialog = view.read(cx);
            dialog.invalid.is_some() && !dialog.can_apply()
        })
}

#[cfg(feature = "test-support")]
pub fn selected_members(workspace: &Workspace, cx: &App) -> Option<Vec<usize>> {
    let modal = workspace.active_modal::<Refactoring>(cx)?;
    let view = modal.read(cx);
    let Some(Step::Input(_, form)) = &view.step else {
        return None;
    };
    (view.pending.is_none() && !form.choices.is_empty())
        .then(|| view.selected.iter().copied().collect())
}

pub fn menu_ready(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<Refactoring>(cx)
        .is_some_and(|modal| {
            let dialog = modal.read(cx);
            dialog.pending.is_none()
                && matches!(&dialog.step, Some(Step::Menu(_, actions)) if !actions.is_empty())
        })
}

pub fn error(workspace: &Workspace, cx: &App) -> Option<String> {
    workspace
        .active_modal::<Refactoring>(cx)?
        .read(cx)
        .error
        .clone()
}

struct Refactoring {
    operation: Option<JavaOperation>,
    project: Entity<Project>,
    workspace: gpui::WeakEntity<Workspace>,
    open_targets: BTreeSet<gpui::EntityId>,
    focus: FocusHandle,
    step: Option<Step>,
    pending: Option<Task<()>>,
    saving: bool,
    error: Option<String>,
    invalid: Option<&'static str>,
    tests: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    signature: Option<(Entity<SignatureEditor>, Subscription)>,
    fields: Vec<Entity<InputField>>,
    field_scroll: ScrollHandle,
    selected: BTreeSet<usize>,
    cursor: usize,
    rows: ListState,
    blocks: Vec<Range<usize>>,
    impact: impact::Impact,
}

impl EventEmitter<DismissEvent> for Refactoring {}

impl Focusable for Refactoring {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ModalView for Refactoring {
    fn fade_out_background(&self) -> bool {
        true
    }

    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        if self.saving {
            DismissDecision::Pending
        } else {
            self.pending = None;
            self.tests = None;
            DismissDecision::Dismiss(true)
        }
    }
}

impl Refactoring {
    fn open_buffers(&self, cx: &App) -> BTreeSet<gpui::EntityId> {
        let Some(workspace) = self.workspace.upgrade() else {
            return BTreeSet::new();
        };
        workspace
            .read(cx)
            .items_of_type::<crate::Editor>(cx)
            .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton())
            .map(|buffer| buffer.entity_id())
            .collect()
    }

    fn check_open_targets(&mut self, cx: &mut Context<Self>) {
        // The preview owns its documents. A live Entity alone cannot tell
        // whether the user closed the last split displaying a target.
        if self.pending.is_none()
            && !self.saving
            && self.invalid.is_none()
            && !self.open_targets.is_empty()
            && !self.open_targets.is_subset(&self.open_buffers(cx))
        {
            self.expire(
                "A file in the preview was closed. Request another preview.",
                cx,
            );
        }
    }

    fn expire(&mut self, reason: &'static str, cx: &mut Context<Self>) {
        self.invalid = Some(reason);
        self.tests = None;
        self.impact.expire_tests();
        cx.notify();
    }

    fn revalidate(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.saving || self.invalid.is_some() {
            return;
        }
        if let Some(reason) = self
            .step
            .as_ref()
            .and_then(|step| step.invalid_reason(self.project.read(cx), cx))
        {
            self.expire(reason, cx);
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(step) = &self.step else { return };
        if self.pending.is_some() || self.saving || !step.can_refresh(self.project.read(cx), cx) {
            return;
        }
        let task = self
            .project
            .update(cx, |project, cx| step.refresh(project, cx));
        self.load(task, window, cx);
    }

    fn load(&mut self, task: Task<Result<Step>>, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.tests = None;
        window.focus(&self.focus, cx);
        self.pending = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.pending = None;
                match result {
                    Ok(step) => this.set_step(step, window, cx),
                    Err(error) => {
                        this.error = Some(request_error(&error));
                        this.focus_first_field(window, cx);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn set_step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        self.cursor = 0;
        self.invalid = None;
        self.open_targets.clear();
        self.fields.clear();
        self.signature = None;
        self.selected.clear();
        match &step {
            Step::Menu(_, candidates) => self
                .rows
                .reset_with_uniform_height(candidates.len(), px(32.)),
            Step::Input(_, form) => {
                if form.is_signature() {
                    let editor = cx.new(|cx| SignatureEditor::new(form, window, cx));
                    let subscription =
                        cx.subscribe(&editor, |this, _, _: &SignatureChanged, cx| {
                            if this.error.take().is_some() {
                                cx.notify();
                            }
                        });
                    self.signature = Some((editor, subscription));
                }
                for field in &form.fields {
                    self.fields.push(cx.new(|cx| {
                        let input =
                            InputField::new(window, cx, &field.label).label(field.label.clone());
                        input.set_text(&field.value, window, cx);
                        input.editor().select_all(window, cx);
                        input
                    }));
                }
                self.selected.extend(form.initial_selection());
                self.rows
                    .reset_with_uniform_height(form.choices.len(), px(32.));
                self.focus_first_field(window, cx);
            }
            Step::Preview(preview) => {
                let open = self.open_buffers(cx);
                self.open_targets
                    .extend(preview.affected_buffer_ids().filter(|id| open.contains(id)));
                self.impact.reset(
                    &preview.files,
                    preview.affected_modules.len(),
                    &preview.warnings,
                );
                self.reset_diff(preview);
                if let Some(task) = preview.related_tests(cx) {
                    let owner = std::sync::Arc::downgrade(preview);
                    self.impact.loading_tests();
                    self.tests = Some(cx.spawn(async move |this, cx| {
                        let response = task.await;
                        this.update(cx, |this, cx| {
                            let Some(Step::Preview(current)) = &this.step else {
                                return;
                            };
                            if !owner.ptr_eq(&std::sync::Arc::downgrade(current))
                                || this.saving
                                || this.invalid.is_some()
                            {
                                return;
                            }
                            this.revalidate(cx);
                            if this.invalid.is_none() {
                                this.impact.finish_tests(match response {
                                    Ok(result) => Some(result),
                                    Err(error) => {
                                        log::debug!(
                                            "Unable to resolve tests for Java preview: {error:#}"
                                        );
                                        None
                                    }
                                });
                                cx.notify();
                            }
                        })
                        .log_err();
                    }));
                }
            }
        }
        self.step = Some(step);
        self.revalidate(cx);
    }

    fn reset_diff(&mut self, preview: &JavaPreview) {
        let Some(file) = preview.files.get(self.cursor) else {
            self.error = Some(ui::t("No changes").to_owned());
            return;
        };
        self.blocks = diff_blocks(&file.diff);
        self.impact.select_file(self.cursor, file);
        let notices = self.impact.notices.len();
        self.rows.reset_with_uniform_height(
            notices + self.blocks.len().max(1),
            px(if notices > self.blocks.len() {
                24.
            } else {
                20. * BLOCK_LINES as f32
            }),
        );
    }

    fn focus_first_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((signature, _)) = &self.signature {
            signature.update(cx, |editor, cx| editor.focus_first(window, cx));
        } else if let Some(field) = self.fields.first() {
            self.field_scroll.scroll_to_item(0);
            window.focus(&field.focus_handle(cx), cx);
        }
    }

    fn cycle_field(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let choices = self.rows.item_count() > 0;
        let count = self.fields.len() + usize::from(choices);
        if count == 0 {
            return;
        }
        let current = self
            .fields
            .iter()
            .position(|field| field.focus_handle(cx).is_focused(window))
            .unwrap_or(self.fields.len());
        let next = if backwards {
            current + count - 1
        } else {
            current + 1
        } % count;
        if let Some(field) = self.fields.get(next) {
            self.field_scroll.scroll_to_item(next);
            window.focus(&field.focus_handle(cx), cx);
        } else {
            window.focus(&self.focus, cx);
            self.rows.scroll_to_reveal_item(self.cursor);
        }
        cx.notify();
    }

    fn needs_selection(&self) -> bool {
        matches!(&self.step, Some(Step::Input(_,form)) if !form.choices.is_empty() && self.selected.is_empty())
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.saving || self.needs_selection() {
            return;
        }
        if self.impact.warning_focus.is_focused(window) && self.has_warning_toggle(window) {
            self.toggle_warnings(window, cx);
            return;
        }
        if matches!(&self.step, Some(Step::Preview(_))) && self.impact.focus.is_focused(window) {
            self.confirm_impact(window, cx);
            return;
        }
        self.revalidate(cx);
        if self.invalid.is_some()
            || (self.error.is_some() && matches!(self.step, Some(Step::Preview(_))))
        {
            self.refresh(window, cx);
            return;
        }
        let task = match &self.step {
            Some(Step::Menu(request, candidates)) => {
                let Some(candidate) = candidates.get(self.cursor) else {
                    return;
                };
                request.choose(candidate.clone(), cx)
            }
            Some(Step::Input(request, form)) => {
                let mut form = form.clone();
                if let Some((signature, _)) = &self.signature {
                    let editor = signature.read(cx);
                    if let Err(error) = editor.apply_to(&mut form, cx) {
                        self.error = (!editor.has_field_error(cx)).then(|| request_error(&error));
                        self.focus_first_field(window, cx);
                        cx.notify();
                        return;
                    }
                }
                let values = self
                    .fields
                    .iter()
                    .map(|field| field.read(cx).text(cx))
                    .collect();
                request.submit(form, values, self.selected.iter().copied().collect(), cx)
            }
            _ => return,
        };
        self.load(task, window, cx);
    }

    fn can_apply(&self) -> bool {
        self.pending.is_none()
            && !self.saving
            && self.error.is_none()
            && self.invalid.is_none()
            && matches!(&self.step, Some(Step::Preview(preview)) if !preview.files.is_empty())
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        self.check_open_targets(cx);
        self.revalidate(cx);
        if !self.can_apply() {
            return;
        }
        let Some(Step::Preview(preview)) = &self.step else {
            return;
        };
        self.tests = None;
        self.saving = true;
        cx.notify();
        let task = self.project.update(cx, |project, cx| {
            project.apply_java_refactoring(preview.clone(), cx)
        });
        // Closing the OS window must not drop an in-flight commit or its rollback.
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => {
                        this.error = Some(request_error(&error));
                        cx.notify();
                    }
                }
            })
            .log_err();
        })
        .detach();
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.saving || index >= self.rows.item_count() {
            return;
        }
        window.focus(&self.focus, cx);
        self.cursor = index;
        match &self.step {
            Some(Step::Menu(..)) => self.submit(window, cx),
            Some(Step::Input(_, form)) => {
                select(&mut self.selected, index, form.multiple);
                self.error = None;
                cx.notify();
            }
            _ => {}
        }
    }

    fn toggle_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Step::Input(_, form)) = &self.step else {
            return;
        };
        if self.pending.is_some() || !form.multiple || form.choices.is_empty() {
            return;
        }
        if self.selected.len() == form.choices.len() {
            self.selected.clear();
        } else {
            self.selected.extend(0..form.choices.len());
        }
        self.error = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn change_file(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(Step::Preview(preview)) = &self.step else {
            return;
        };
        let next = self.cursor.saturating_add_signed(by);
        if (next != self.cursor || self.impact.showing_detail()) && next < preview.files.len() {
            let preview = preview.clone();
            self.cursor = next;
            self.reset_diff(&preview);
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if self.pending.is_some() || self.saving || self.signature.is_some() || modifiers.alt {
            return;
        }
        let key = event.keystroke.key.as_str();
        if modifiers.control || modifiers.platform {
            if key == "a"
                && !modifiers.shift
                && self.focus.is_focused(window)
                && matches!(&self.step, Some(Step::Input(_, form)) if form.multiple && !form.choices.is_empty())
            {
                self.toggle_all(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.has_warning_toggle(window) && self.warning_key(key, modifiers.shift, window, cx) {
            cx.stop_propagation();
            return;
        }
        if matches!(&self.step, Some(Step::Preview(_))) && self.impact_key(key, window, cx) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if key == "tab" && !self.fields.is_empty() {
            self.cycle_field(modifiers.shift, window, cx);
        } else if !self.focus.is_focused(window) {
            return;
        } else if matches!(self.step, Some(Step::Preview(..))) {
            let page = (self.rows.viewport_bounds().size.height - px(24.)).max(px(24.));
            match key {
                "left" => self.change_file(-1, cx),
                "right" => self.change_file(1, cx),
                "up" => self.rows.scroll_by(px(-22.)),
                "down" => self.rows.scroll_by(px(22.)),
                "pageup" => self.rows.scroll_by(-page),
                "pagedown" => self.rows.scroll_by(page),
                "home" => self.rows.scroll_to(Default::default()),
                "end" => self.rows.scroll_to_end(),
                _ => return,
            }
        } else if self.rows.item_count() > 0 {
            let last = self.rows.item_count() - 1;
            match key {
                "up" => self.cursor = self.cursor.saturating_sub(1),
                "down" => self.cursor = (self.cursor + 1).min(last),
                "home" => self.cursor = 0,
                "end" => self.cursor = last,
                "space" if matches!(self.step, Some(Step::Input(..))) => {
                    self.activate(self.cursor, window, cx)
                }
                _ => return,
            }
            self.rows.scroll_to_reveal_item(self.cursor);
            if matches!(self.step, Some(Step::Menu(..))) {
                self.error = None;
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn request_error(error: &anyhow::Error) -> String {
    // JDT errors may append a stack trace or return a JSON payload as their message.
    let message = error.to_string();
    let summary = message.lines().next().unwrap_or_default().trim();
    if summary.is_empty() || summary.starts_with(['{', '[']) || summary.contains("{\"") {
        ui::t("Could not resolve the Java code action").to_owned()
    } else {
        ui::t(summary).to_owned()
    }
}

fn select(selected: &mut BTreeSet<usize>, index: usize, multiple: bool) {
    if !multiple {
        selected.clear();
    }
    if !selected.remove(&index) {
        selected.insert(index);
    }
}

// Index chunks, not individual lines, so a large generated file doesn't need
// millions of list entries. GPUI wraps long lines at the actual viewport width.
const BLOCK_LINES: usize = 24;

fn diff_blocks(diff: &str) -> Vec<Range<usize>> {
    let mut blocks = Vec::new();
    let mut start = 0;
    for (end, _) in diff
        .match_indices('\n')
        .skip(BLOCK_LINES - 1)
        .step_by(BLOCK_LINES)
    {
        blocks.push(start..end + 1);
        start = end + 1;
    }
    if start < diff.len() {
        blocks.push(start..diff.len());
    }
    blocks
}

fn notice(id: impl Into<gpui::ElementId>, message: impl Into<SharedString>, color: Color) -> Div {
    let message = message.into();
    h_flex()
        .w_full()
        .min_w_0()
        .flex_none()
        .gap_2()
        .items_start()
        .child(
            Icon::new(if color == Color::Muted {
                IconName::Info
            } else {
                IconName::Warning
            })
            .size(IconSize::Small)
            .color(color),
        )
        .child(
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .role(Role::Label)
                .aria_label(message.clone())
                .child(Label::new(message).size(LabelSize::Small).color(color)),
        )
}

fn file_description(file: &PreviewFile) -> (&'static str, Color, String) {
    match (&file.old_path, &file.new_path) {
        (None, Some(path)) => (ui::t("Create"), Color::Created, path.clone()),
        (Some(path), None) => (ui::t("Delete"), Color::Deleted, path.clone()),
        (Some(old), Some(new)) if old != new => {
            (ui::t("Move"), Color::Modified, format!("{old} → {new}"))
        }
        (Some(path), _) => (ui::t("Edit"), Color::Modified, path.clone()),
        (None, None) => (ui::t("No changes"), Color::Muted, String::new()),
    }
}

impl Refactoring {
    fn diff_row(&self, preview: &JavaPreview, index: usize, cx: &App) -> AnyElement {
        let Some(file) = preview.files.get(self.cursor) else {
            return div().into_any_element();
        };
        if let Some((message, color)) = self.impact.notices.get(index) {
            return notice(("refactoring-diff-notice", index), message.clone(), *color)
                .px_2()
                .py_1()
                .into_any_element();
        }
        let index = index - self.impact.notices.len();
        let Some(block) = self
            .blocks
            .get(index)
            .and_then(|range| file.diff.get(range.clone()))
        else {
            return div()
                .p_2()
                .child(Label::new(ui::t("No text changes")).color(Color::Muted))
                .into_any_element();
        };
        let theme = cx.theme();
        v_flex()
            .w_full()
            .font_buffer(cx)
            .text_ui(cx)
            .whitespace_normal()
            .children(block.lines().map(|line| {
                let row = div().w_full().px_2().min_h_5();
                match line.as_bytes().first() {
                    Some(b'+') => row.bg(theme.status().created.opacity(0.16)),
                    Some(b'-') => row.bg(theme.status().deleted.opacity(0.16)),
                    Some(b'@') => row
                        .bg(theme.colors().element_background)
                        .text_color(theme.colors().text_accent),
                    _ => row,
                }
                .child(line.replace('\t', "    "))
            }))
            .into_any_element()
    }

    fn row(&self, index: usize, window: &Window, cx: &Context<Self>) -> AnyElement {
        let (label, kind, multiple) = match &self.step {
            Some(Step::Menu(_, candidates)) => {
                let Some(candidate) = candidates.get(index) else {
                    return div().into_any_element();
                };
                (ui::t(&candidate.title), Some(candidate.kind.as_str()), None)
            }
            Some(Step::Input(_, form)) => {
                let Some(label) = form.choices.get(index) else {
                    return div().into_any_element();
                };
                (label.as_str(), None, Some(form.multiple))
            }
            Some(Step::Preview(preview)) => return self.diff_row(preview, index, cx),
            None => return div().into_any_element(),
        };
        let active = self.cursor == index && self.focus.is_focused(window);
        let checked = self.selected.contains(&index);
        let label = SharedString::from(label.to_owned());
        let colors = cx.theme().colors();
        h_flex()
            .id(("java-refactoring-option", index))
            .role(Role::ListBoxOption)
            .aria_label(label.clone())
            .aria_selected(if multiple.is_some() { checked } else { active })
            .w_full()
            .min_h_8()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(active, |row| {
                row.aria_active_descendant()
                    .bg(colors.ghost_element_selected)
            })
            .when(!active, |row| {
                row.hover(|style| style.bg(colors.ghost_element_hover))
            })
            .when_some(multiple, |row, multiple| {
                if multiple {
                    row.child(
                        Checkbox::new(("java-check", index), checked.into())
                            .visualization_only(true),
                    )
                } else {
                    row.child(
                        Icon::new(if checked {
                            IconName::Check
                        } else {
                            IconName::Circle
                        })
                        .size(IconSize::Small)
                        .color(if checked {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                }
            })
            .when_some(kind, |row, kind| {
                let icon = match kind {
                    "source.generate.hashCodeEquals" => IconName::Hash,
                    "source.generate.delegateMethods" => IconName::Link,
                    "source.generate.accessors" => IconName::ArrowRightLeft,
                    "source.overrideMethods" => IconName::ReplyArrowRight,
                    "source.generate.constructors" => IconName::Plus,
                    "source.generate.toString" => IconName::FileTextOutlined,
                    "refactor.move" => IconName::ArrowRight,
                    _ => IconName::Code,
                };
                row.child(Icon::new(icon).color(if active { Color::Accent } else { Color::Muted }))
            })
            .child(Label::new(label.clone()).flex_1().truncate_middle())
            .tooltip(Tooltip::text(label))
            .on_click(cx.listener(move |this, _, window, cx| this.activate(index, window, cx)))
            .into_any_element()
    }

    fn preview_toolbar(&self, preview: &JavaPreview, window: &Window, cx: &Context<Self>) -> Div {
        let compact = impact::compact(window);
        let shown = self.impact.shown(window);
        let toggle = if shown {
            ui::t("Hide impact tree")
        } else {
            ui::t("Show impact tree")
        };
        let owner = cx.weak_entity();
        let file_picker = ui::PopoverMenu::new("java-files")
            .trigger(
                Button::new(
                    "java-file-picker",
                    format!(
                        "{}  {} / {}",
                        ui::t("File"),
                        self.cursor + 1,
                        preview.files.len()
                    ),
                )
                .disabled(self.saving)
                .tab_index(0_isize)
                .label_size(LabelSize::Small)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let dialog = owner.upgrade()?;
                let Some(Step::Preview(preview)) = &dialog.read(cx).step else {
                    return None;
                };
                let preview = preview.clone();
                Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (index, file) in preview.files.iter().enumerate() {
                        let owner = owner.clone();
                        let (action, _, path) = file_description(file);
                        menu =
                            menu.entry(format!("{action} · {path}"), None, move |window, cx| {
                                owner
                                    .update(cx, |dialog, cx| {
                                        dialog.change_file(
                                            index as isize - dialog.cursor as isize,
                                            cx,
                                        );
                                        dialog.show_diff(window, cx);
                                    })
                                    .log_err();
                            });
                    }
                    menu
                }))
            });
        let mut bar = h_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .flex_none()
            .child(
                IconButton::new("toggle-java-impact", IconName::ListTree)
                    .aria_label(toggle)
                    .aria_expanded(shown)
                    .tooltip(Tooltip::text(toggle))
                    .tab_index(0_isize)
                    .disabled(self.saving)
                    .toggle_state(shown)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_tree(window, cx))),
            )
            .child(
                div()
                    .id("java-refactoring-title")
                    .flex_1()
                    .min_w_0()
                    .tooltip(Tooltip::text(ui::t(&preview.title).to_owned()))
                    .child(Label::new(ui::t(&preview.title).to_owned()).truncate()),
            );
        if !compact {
            for (name, count, color) in [
                (ui::t("Modules"), self.impact.modules, Color::Muted),
                (
                    ui::t("File operations"),
                    self.impact.operations,
                    Color::Warning,
                ),
            ] {
                if count > 0 {
                    bar = bar.child(
                        Label::new(format!("{name}  {count}"))
                            .size(LabelSize::Small)
                            .color(color),
                    );
                }
            }
        }
        if let Some(indicator) = self.test_indicator(compact, cx) {
            bar = bar.child(indicator);
        }
        bar.child(
            IconButton::new("java-previous-file", IconName::ChevronLeft)
                .tab_index(0_isize)
                .disabled(self.saving || self.cursor == 0)
                .aria_label(ui::t("Previous file"))
                .tooltip(Tooltip::text(ui::t("Previous file")))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.change_file(-1, cx);
                    this.show_diff(window, cx);
                })),
        )
        .child(file_picker)
        .child(
            IconButton::new("java-next-file", IconName::ChevronRight)
                .tab_index(0_isize)
                .disabled(self.saving || self.cursor + 1 >= preview.files.len())
                .aria_label(ui::t("Next file"))
                .tooltip(Tooltip::text(ui::t("Next file")))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.change_file(1, cx);
                    this.show_diff(window, cx);
                })),
        )
    }

    fn file_header(&self, preview: &JavaPreview, window: &Window, cx: &Context<Self>) -> Div {
        let Some(file) = preview.files.get(self.cursor) else {
            return div();
        };
        let (operation, color, path) = file_description(file);
        let scope = match file.test_source {
            Some(true) => ui::t("Test sources"),
            Some(false) => ui::t("Production sources"),
            None => ui::t("Unclassified"),
        };
        let edited = if file.edit_count == 1 {
            ui::t("1 edit").to_owned()
        } else {
            format!("{} {}", file.edit_count, ui::t("edits"))
        };
        let compact = impact::compact(window);
        let path_label = |path: String| {
            div().min_w_0().flex_1().child(
                Label::new(path)
                    .buffer_font(cx)
                    .size(LabelSize::Small)
                    .truncate_start(),
            )
        };
        let description = format!("{operation} · {path} · {scope} · {edited}");
        h_flex()
            .w_full()
            .min_w_0()
            .h_8()
            .flex_none()
            .px_2()
            .gap_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(operation)
                    .size(LabelSize::Small)
                    .color(color)
                    .flex_none(),
            )
            .child(
                h_flex()
                    .id("java-change-path")
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .aria_label(description.clone())
                    .tooltip(Tooltip::text(description))
                    .map(|slot| match (&file.old_path, &file.new_path) {
                        (Some(old), Some(new)) if old != new => slot
                            .child(path_label(old.clone()))
                            .child(Label::new("→").color(Color::Muted))
                            .child(path_label(new.clone())),
                        _ => slot.child(path_label(path)),
                    })
                    .when_some(file.first_changed_line, |slot, line| {
                        slot.child(
                            Label::new(format!(":{line}"))
                                .size(LabelSize::Small)
                                .color(Color::Accent)
                                .flex_none(),
                        )
                    }),
            )
            .when(!compact, |header| {
                header.child(Label::new(scope).size(LabelSize::Small).color(Color::Muted))
            })
            .child(
                Label::new(edited)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .flex_none(),
            )
    }

    fn preview_body(
        &self,
        preview: &JavaPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let show_tree = self.impact.shown(window);
        let compact = impact::compact(window);
        let pane = h_flex()
            .w_full()
            .min_h_0()
            .flex_1()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .when(show_tree, |pane| pane.child(self.impact_tree(window, cx)))
            .when(!compact || !show_tree, |pane| {
                if let Some(detail) = self.impact_detail(preview, window, cx) {
                    return pane.child(detail);
                }
                let list = list(
                    self.rows.clone(),
                    cx.processor(|this, index, window, cx| this.row(index, window, cx)),
                );
                pane.child(
                    v_flex()
                        .h_full()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .debug_selector(|| "java-refactoring-diff".into())
                        .child(self.file_header(preview, window, cx))
                        .child(
                            div()
                                .id("java-refactoring-list")
                                .relative()
                                .w_full()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .bg(cx.theme().colors().editor_background)
                                .vertical_scrollbar_for(&self.rows, window, cx)
                                .child(list.size_full()),
                        ),
                )
            });
        let short = impact::short(window);
        let show_notices = self.invalid.is_none() && self.error.is_none();
        let consequence = if preview.undo {
            ui::t("This will undo the entire refactoring and save all affected files.")
        } else {
            ui::t(
                "All affected files will be saved. Use Refactor → Undo Java Refactoring to undo this change.",
            )
        };
        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .gap_2()
            .when(short, |body| body.gap_1())
            .child(self.preview_toolbar(preview, window, cx))
            .child(pane)
            .when(
                show_notices
                    && !self.impact.warnings.is_empty()
                    && (!short || self.impact.warnings_expanded),
                |body| body.child(self.impact_warnings(window, cx)),
            )
            .when(show_notices, |body| {
                if short && !self.impact.warnings.is_empty() {
                    body.child(self.warning_summary(preview.undo, consequence, cx))
                } else {
                    body.child(notice(
                        "refactoring-save-consequence",
                        consequence,
                        Color::Muted,
                    ))
                }
            })
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut body = v_flex().w_full().min_h_0().flex_1().gap_2().px_3().pb_2();
        if self.pending.is_some() {
            return body
                .justify_center()
                .child(Label::new(ui::t("Loading Java edits…")).color(Color::Muted));
        }
        let mut after = None;
        match &self.step {
            Some(Step::Menu(_, candidates)) => {
                if candidates.is_empty() {
                    let message = if self.operation.is_some() {
                        ui::t("JDT LS did not offer this operation for the current selection.")
                    } else {
                        ui::t("JDT LS did not offer a refactoring for this selection.")
                    };
                    body = body.child(Label::new(message));
                }
                if self.operation.is_none() {
                    after = Some(notice(
                        "refactoring-availability",
                        ui::t(
                            "Safe delete and package moves are unavailable without semantic support from JDT LS.",
                        ),
                        Color::Muted,
                    ));
                }
            }
            Some(Step::Input(request, form)) => {
                if self.signature.is_none() {
                    body = body.child(Label::new(ui::t(request.title()).to_owned()).truncate());
                }
                if form.replaces_existing_methods() {
                    after = Some(notice(
                        "refactoring-replace-risk",
                        ui::t("Existing methods may be replaced. Review the diff before applying."),
                        Color::Warning,
                    ));
                }
                if let Some((editor, _)) = &self.signature {
                    body = body.child(v_flex().flex_1().min_h_0().w_full().child(editor.clone()));
                }
                if !self.fields.is_empty() {
                    body = body.child(
                        v_flex()
                            .id("java-refactoring-fields")
                            .w_full()
                            .gap_2()
                            .min_h_0()
                            .when(form.choices.is_empty(), |fields| fields.flex_1())
                            .when(!form.choices.is_empty(), |fields| fields.max_h(px(120.)))
                            .overflow_y_scroll()
                            .track_scroll(&self.field_scroll)
                            .children(self.fields.iter().cloned()),
                    );
                }
                if !form.choices.is_empty() {
                    let all = self.selected.len() == form.choices.len();
                    body = body.child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(ui::t("Space to select"))
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            )
                            .child(div().flex_1())
                            .when(form.multiple, |row| {
                                row.child(
                                    Label::new(format!(
                                        "{} / {}",
                                        self.selected.len(),
                                        form.choices.len()
                                    ))
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                                )
                                .child(
                                    Button::new(
                                        "java-refactoring-select-all",
                                        if all {
                                            ui::t("Deselect all")
                                        } else {
                                            ui::t("Select all")
                                        },
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| this.toggle_all(window, cx),
                                    )),
                                )
                            }),
                    );
                }
            }
            Some(Step::Preview(preview)) => {
                body = body.child(self.preview_body(preview, window, cx));
            }
            None => {}
        }
        if self.rows.item_count() > 0 && !matches!(self.step, Some(Step::Preview(_))) {
            let rows = list(
                self.rows.clone(),
                cx.processor(|this, index, window, cx| this.row(index, window, cx)),
            );
            body = body.child(
                div()
                    .id("java-refactoring-list")
                    .relative()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .overflow_hidden()
                    .role(Role::ListBox)
                    .vertical_scrollbar_for(&self.rows, window, cx)
                    .child(rows.size_full()),
            );
        }
        let error = self
            .error
            .clone()
            .or_else(|| self.invalid.map(|reason| ui::t(reason).to_owned()));
        body.children(after).when_some(error, |body, error| {
            body.child(
                div()
                    .id("java-refactoring-error")
                    .debug_selector(|| "java-refactoring-error".into())
                    .role(Role::Alert)
                    .aria_label(error.clone())
                    .flex_none()
                    .max_h(px(88.))
                    .overflow_y_scroll()
                    .child(notice("refactoring-error", error, Color::Error)),
            )
        })
    }

    fn footer(&self, cx: &Context<Self>) -> ModalFooter {
        let mut controls = h_flex()
            .gap_2()
            .debug_selector(|| "java-refactoring-actions".into());
        if self.saving {
            controls = controls.child(Label::new(ui::t("Saving…")).color(Color::Muted));
        } else {
            controls = controls.child(
                Button::new("java-refactoring-cancel", ui::t("Cancel"))
                    .key_binding(KeyBinding::for_action_in(&menu::Cancel, &self.focus, cx))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            );
            if self.pending.is_none()
                && (self.invalid.is_some()
                    || (self.error.is_some() && matches!(self.step, Some(Step::Preview(_)))))
            {
                if self
                    .step
                    .as_ref()
                    .is_some_and(|step| step.can_refresh(self.project.read(cx), cx))
                {
                    controls = controls.child(
                        Button::new("java-refactoring-refresh", ui::t("Refresh preview"))
                            .key_binding(KeyBinding::for_action_in(&menu::Confirm, &self.focus, cx))
                            .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                            .tab_index(0_isize)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    );
                }
            } else if self.pending.is_none() {
                let primary = match &self.step {
                    Some(Step::Menu(_, actions)) if !actions.is_empty() => Some(ui::t("Continue")),
                    Some(Step::Input(..)) => Some(ui::t("Preview")),
                    Some(Step::Preview(preview)) if self.can_apply() => Some(if preview.undo {
                        ui::t("Undo and save")
                    } else {
                        ui::t("Apply and save")
                    }),
                    _ => None,
                };
                if let Some(primary) = primary {
                    let apply = self.can_apply();
                    let binding = if apply {
                        KeyBinding::for_action_in(&menu::SecondaryConfirm, &self.focus, cx)
                    } else {
                        KeyBinding::for_action_in(&menu::Confirm, &self.focus, cx)
                    };
                    controls = controls.child(
                        Button::new(
                            if apply {
                                "java-refactoring-apply"
                            } else {
                                "java-refactoring-confirm"
                            },
                            primary,
                        )
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .disabled(self.needs_selection())
                        .key_binding(binding)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if apply {
                                    this.apply(cx);
                                } else {
                                    this.submit(window, cx);
                                }
                            },
                        )),
                    );
                }
            }
        }
        ModalFooter::new().end_slot(controls)
    }
}

fn dialog_width(window: &Window, review: bool) -> Pixels {
    // ModalLayer centers its wrapper using the requested width, before max_w
    // constrains the child. Clamp the width before it participates in layout.
    px(if review { 1080. } else { 620. }).min(window.viewport_size().width * 0.94)
}

impl Render for Refactoring {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let review = matches!(self.step, Some(Step::Preview(..)));
        let height = match &self.step {
            Some(Step::Preview(..)) => 640.,
            Some(Step::Menu(_, actions)) if self.operation.is_some() && !actions.is_empty() => {
                (118. + actions.len() as f32 * 32.).min(490.)
            }
            Some(Step::Menu(_, actions)) => (174. + actions.len() as f32 * 32.).min(490.),
            Some(Step::Input(..)) if self.signature.is_some() => 492.,
            Some(Step::Input(_, form)) => {
                (184. + self.fields.len() as f32 * 70. + form.choices.len() as f32 * 32.)
                    .clamp(280., 540.)
            }
            None => 190.,
        };
        let title = if self.signature.is_some() {
            JavaOperation::ChangeSignature.label()
        } else {
            self.operation
                .map_or_else(|| ui::t("Java Refactoring"), JavaOperation::label)
        };
        let header = ModalHeader::new()
            .icon(
                Icon::new(if review {
                    IconName::DiffUnified
                } else {
                    IconName::Code
                })
                .color(Color::Muted),
            )
            .headline(title)
            .when(review, |header| {
                header.child(Label::new(ui::t("Preview")).color(Color::Accent))
            });
        v_flex()
            .id("java-refactoring")
            .debug_selector(|| "java-refactoring-dialog".into())
            .role(Role::Dialog)
            .aria_label(title)
            .key_context("JavaRefactoring")
            .track_focus(&self.focus)
            .w(
                if self.operation.is_some() && matches!(&self.step, Some(Step::Menu(..))) {
                    dialog_width(window, false).min(rems(28.).to_pixels(window.rem_size()))
                } else if self.signature.is_some() {
                    px(716.).min(window.viewport_size().width * 0.94)
                } else {
                    dialog_width(window, review)
                },
            )
            .h(px(height))
            .max_h(window.viewport_size().height * 0.76)
            .elevation_3(cx)
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                if !this.saving {
                    cx.emit(DismissEvent)
                }
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.submit(window, cx)))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, _, cx| this.apply(cx)))
            .on_key_down(cx.listener(Self::key_down))
            .child(header)
            .child(self.body(window, cx))
            .child(self.footer(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Editor, editor_tests::init_test};
    use gpui::TestAppContext;
    use project::FakeFs;
    use workspace::MultiWorkspace;

    #[gpui::test]
    fn java_shortcuts_select_a_specific_semantic_operation(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        cx.update(|cx| {
            for platform in ["macos", "linux", "windows"] {
                let path = format!("keymaps/default-{platform}.json");
                let keys = settings::KeymapFile::load_asset_allow_partial_failure(&path, cx)
                    .expect("editor shortcuts");
                let keymap = gpui::Keymap::new(keys);
                let stack = |ext| {
                    [
                        gpui::KeyContext::parse("Workspace").expect("workspace"),
                        gpui::KeyContext::parse("Pane").expect("pane"),
                        gpui::KeyContext::parse(&format!("Editor mode=full extension={ext}"))
                            .expect("editor"),
                    ]
                };
                for (mac, other, action) in [
                    ("cmd-n", "alt-insert", "java::Generate"),
                    ("cmd-f6", "ctrl-f6", "java::ChangeSignature"),
                    ("cmd-alt-m", "ctrl-alt-m", "java::ExtractMethod"),
                    ("cmd-alt-v", "ctrl-alt-v", "java::IntroduceVariable"),
                    ("cmd-alt-f", "ctrl-alt-f", "java::IntroduceField"),
                    ("cmd-alt-c", "ctrl-alt-c", "java::IntroduceConstant"),
                    ("cmd-alt-n", "ctrl-alt-n", "java::Inline"),
                    ("f6", "f6", "java::Move"),
                ] {
                    let key = if platform == "macos" { mac } else { other };
                    let input = [
                        gpui::Keystroke::parse_with_os(key, cx.platform_info().os).expect("key")
                    ];
                    let (bindings, pending) = keymap.bindings_for_input(&input, &stack("java"));
                    assert!(!pending, "{key} is a chord prefix");
                    assert_eq!(
                        bindings.first().map(|binding| binding.action().name()),
                        Some(action),
                        "{platform} {key}"
                    );
                    let (plain, _) = keymap.bindings_for_input(&input, &stack("txt"));
                    assert!(
                        plain
                            .iter()
                            .all(|binding| binding.action().name() != action),
                        "{key} must be scoped to Java"
                    );
                }
            }
        });
    }

    #[gpui::test]
    async fn failed_request_cannot_apply_and_dismissal_restores_editor_focus(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        let editor = cx.new_window_entity(|window, cx| {
            let buffer = cx.new(|cx| language::Buffer::local("class A {}", cx));
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let failure = anyhow::anyhow!("internal server detail")
                .context("Action unavailable\n    at org.eclipse.jdt.Test.run(Test.java:42)");
            show(
                workspace.clone(),
                project,
                Task::ready(Err(failure)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SecondaryConfirm);
        let dialog = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(error(workspace, cx).as_deref(), Some("Action unavailable"));
            assert!(!preview_ready(workspace, cx));
            workspace
                .active_modal::<Refactoring>(cx)
                .expect("failed request must remain visible")
        });
        dialog.update(cx, |dialog, _| dialog.saving = true);
        cx.dispatch_action(menu::Cancel);
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.hide_modal(window, cx));
            assert!(workspace.active_modal::<Refactoring>(cx).is_some());
        });
        dialog.update(cx, |dialog, _| dialog.saving = false);
        cx.dispatch_action(menu::Cancel);
        cx.update(|window, cx| {
            assert!(workspace.read(cx).active_modal::<Refactoring>(cx).is_none());
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn java_refactoring_keyboard_and_mouse_review_the_same_edits(cx: &mut TestAppContext) {
        use crate::test::editor_lsp_test_context::EditorLspTestContext;
        use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
        use project::{
            java_refactoring::Invocation,
            trusted_worktrees::{self, PathTrust, TrustedWorktrees},
        };
        use serde_json::json;
        use std::{sync::Arc, time::Duration};

        let root = EditorLspTestContext::root_path();
        let directory = root.join("dir");
        let mut cx = EditorLspTestContext::new_with_adapter(
            Language::new(LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher { path_suffixes: vec!["java".into()], ..Default::default() }),
                ..Default::default()
            }, None),
            FakeLspAdapter {
                name: "jdtls",
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(lsp::TextDocumentSyncKind::INCREMENTAL)),
                    rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                        prepare_provider: Some(true),
                        work_done_progress_options: Default::default(),
                    })),
                    ..Default::default()
                },
                initializer: Some(Box::new(move |server| {
                    server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(move |params, _| async move {
                        let source = root.join("dir");
                        Ok(match params.command.as_str() {
                            "java.project.getAll" => Some(json!([lsp::Uri::from_file_path(root).expect("root")])),
                            "java.project.listSourcePaths" => Some(json!({"status":true,"data":[{"projectName":"orders","path":source}]})),
                            "java.project.getSettings" => Some(json!({
                                "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                                "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":source}]
                            })),
                            _ => None,
                        })
                    });
                })),
                ..Default::default()
            },
            cx,
        ).await;
        let workspace = cx.workspace.clone();
        let (project, fs) = cx.update(|_, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let project = workspace.read(cx).project().clone();
            let store = project.read(cx).worktree_store();
            let tree = project
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    )
                });
            let fs = project.read(cx).fs().as_fake();
            (project, fs)
        });
        let declaration = "class Order { int total; }";
        let caller = "class Cart { int value(Order order) { return order.total; } }";
        fs.insert_tree(
            &directory,
            json!({"Order.java":declaration,"Cart.java":caller}),
        )
        .await;
        cx.run_until_parked();
        let (buffer, _registration) = cx
            .update(|_, cx| {
                project.update(cx, |project, cx| {
                    project.open_local_buffer_with_lsp(directory.join("Order.java"), cx)
                })
            })
            .await
            .expect("saved source");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        let range = |text: &str| {
            let column = text.find("total").expect("identifier") as u32;
            lsp::Range::new(
                lsp::Position::new(0, column),
                lsp::Position::new(0, column + 5),
            )
        };
        cx.lsp
            .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(
                move |_, _| async move {
                    Ok(Some(lsp::PrepareRenameResponse::Range(range(declaration))))
                },
            );
        cx.lsp
            .set_request_handler::<lsp::request::Rename, _, _>(move |params, _| {
                let changes = [("Order.java", declaration), ("Cart.java", caller)]
                    .into_iter()
                    .map(|(file, text)| {
                        let uri = lsp::Uri::from_file_path(directory.join(file)).expect("file");
                        (
                            uri,
                            vec![lsp::TextEdit::new(range(text), params.new_name.clone())],
                        )
                    })
                    .collect();
                async move {
                    Ok(Some(lsp::WorkspaceEdit {
                        changes: Some(changes),
                        ..Default::default()
                    }))
                }
            });
        cx.simulate_resize(gpui::size(px(1250.), px(900.)));
        cx.update(|window, cx| {
            let anchor = buffer
                .read(cx)
                .anchor_after(declaration.find("total").expect("offset"));
            let request = project.update(cx, |project, cx| {
                project.java_refactor(
                    buffer.clone(),
                    anchor..anchor,
                    None,
                    Invocation::Rename("amount".into()),
                    cx,
                )
            });
            show(workspace.clone(), project, request, window, cx);
        });
        cx.run_until_parked();
        let dialog = cx.update(|_, cx| {
            let dialog = workspace
                .read(cx)
                .active_modal::<Refactoring>(cx)
                .expect("preview");
            assert!(dialog.read(cx).can_apply(), "{:?}", dialog.read(cx).error);
            dialog
        });
        cx.simulate_accessibility_activation();
        // The optimized GPUI renderer omits selector bounds. Use actual list
        // geometry for pointer input and verify the accessible surface in both builds.
        let surface = |cx: &mut EditorLspTestContext| {
            cx.update(|window, _| window.debug_a11y_tree_json().expect("dialog accessibility"))
        };
        let tree = cx.update(|_, cx| dialog.read(cx).impact.row_bounds(1));
        let diff = cx.update(|_, cx| dialog.read(cx).rows.viewport_bounds());
        assert!(tree.right() <= diff.left());
        #[cfg(debug_assertions)]
        {
            let tree = cx.debug_bounds("java-impact-tree").expect("module tree");
            let diff = cx.debug_bounds("java-refactoring-diff").expect("diff");
            assert!(tree.right() <= diff.left());
        }
        cx.simulate_keystrokes("right");
        cx.update(|_, cx| assert_eq!(dialog.read(cx).cursor, 1));
        let row = cx.update(|_, cx| dialog.read(cx).impact.row_bounds(1));
        #[cfg(debug_assertions)]
        assert!(
            cx.debug_bounds("java-impact-row-1")
                .expect("first file")
                .contains(&row.center())
        );
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(dialog.read(cx).cursor, 0));
        for (width, height) in [(730., 610.), (465., 750.), (465., 450.)] {
            let viewport = gpui::size(px(width), px(height));
            cx.simulate_resize(viewport);
            cx.run_until_parked();
            let visible = |bounds: gpui::Bounds<Pixels>| {
                assert!(
                    bounds.left() >= px(0.)
                        && bounds.right() <= viewport.width
                        && bounds.top() >= px(0.)
                        && bounds.bottom() <= viewport.height
                        && bounds.size.width > px(0.)
                        && bounds.size.height > px(0.),
                    "{bounds:?} outside {viewport:?}"
                );
            };
            let assert_pane = |cx: &mut EditorLspTestContext, tree: bool| {
                let aria = surface(cx);
                assert!(aria.contains("Dialog"));
                assert_eq!(aria.contains("TreeItem"), tree);
                cx.update(|window, cx| {
                    let view = dialog.read(cx);
                    assert_eq!(view.impact.shown(window), tree);
                    visible(if tree {
                        view.impact.row_bounds(1)
                    } else {
                        view.rows.viewport_bounds()
                    });
                });
                #[cfg(debug_assertions)]
                {
                    visible(cx.debug_bounds("java-refactoring-dialog").expect("dialog"));
                    if tree {
                        visible(cx.debug_bounds("java-impact-tree").expect("impact"));
                        visible(cx.debug_bounds("java-impact-row-1").expect("first file"));
                        assert!(cx.debug_bounds("java-refactoring-diff").is_none());
                    } else {
                        visible(cx.debug_bounds("java-refactoring-diff").expect("diff"));
                        assert!(cx.debug_bounds("java-impact-tree").is_none());
                    }
                }
            };
            assert_pane(&mut cx, false);
            cx.simulate_keystrokes("tab");
            assert_pane(&mut cx, true);
            cx.simulate_keystrokes("tab");
            assert_pane(&mut cx, false);
        }
        cx.simulate_keystrokes("tab down");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert_eq!(view.cursor, 1);
            assert!(view.focus.is_focused(window));
            assert!(view.can_apply());
        });
        #[cfg(debug_assertions)]
        assert!(cx.debug_bounds("java-refactoring-diff").is_some());
        cx.update(|_, cx| {
            dialog.update(cx, |view, cx| {
                view.impact.loading_tests();
                view.impact.finish_tests(Some(RelatedTests {
                    tests: vec![project::java_refactoring::RelatedTest {
                        module: "multi-module-application".into(),
                        class: "com.example.multimodule.application.OrderApplicationTest".into(),
                        method: "contextLoads".into(),
                        path: "application/src/test/java/com/example/OrderApplicationTest.java"
                            .into(),
                        line: 19,
                        call_path: "OrderApplicationTest.contextLoads → Cart.submit → Order.total"
                            .into(),
                        depth: 2,
                        discovered: false,
                        change: Some(1),
                    }],
                    partial: true,
                }));
                cx.notify();
            });
        });
        cx.simulate_keystrokes("tab end enter");
        cx.run_until_parked();
        let check_warnings = |cx: &mut EditorLspTestContext, expanded: bool| {
            let aria = surface(cx);
            assert!(aria.contains(ui::t("Show test changes")));
            assert!(aria.contains(ui::t("Apply and save")));
            cx.update(|_, cx| {
                let view = dialog.read(cx);
                assert!(view.impact.showing_detail() && view.can_apply());
                assert_eq!(view.impact.warnings_expanded, expanded);
            });
            #[cfg(debug_assertions)]
            {
                let modal = cx.debug_bounds("java-refactoring-dialog").expect("dialog");
                let detail = cx.debug_bounds("java-impact-detail").expect("test detail");
                let actions = cx
                    .debug_bounds("java-refactoring-actions")
                    .expect("available actions");
                assert!(
                    detail.bottom() <= actions.top() && actions.bottom() <= modal.bottom(),
                    "test details must scroll independently of the actions: {detail:?}, {actions:?}, {modal:?}"
                );
                let warnings = cx.debug_bounds("java-refactoring-warnings");
                assert_eq!(warnings.is_some(), expanded);
                if let Some(warnings) = warnings {
                    assert!(warnings.bottom() < actions.top());
                }
            }
        };
        check_warnings(&mut cx, false);
        cx.simulate_keystrokes("shift-tab space");
        check_warnings(&mut cx, true);
        cx.simulate_keystrokes("down up space tab");
        check_warnings(&mut cx, false);
        cx.update(|window, cx| assert!(dialog.read(cx).focus.is_focused(window)));
        let original = cx.update(|_, cx| dialog.read(cx).project.clone());
        let peer = cx
            .update(|_, cx| {
                original.update(cx, |project, cx| {
                    project.open_local_buffer(root.join("dir/Cart.java"), cx)
                })
            })
            .await
            .expect("second document");
        let writes = fs.write_count_for_path(root.join("dir/Order.java"));
        cx.update(|_, cx| {
            peer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, " ")], None, cx);
                buffer.finalize_last_transaction();
                assert!(buffer.undo(cx).is_some());
            })
        });
        cx.run_until_parked();
        let aria = surface(&mut cx);
        assert!(aria.contains("Alert") && aria.contains(ui::t("Refresh preview")));
        assert!(!aria.contains(ui::t("Apply and save")));
        #[cfg(debug_assertions)]
        {
            assert!(cx.debug_bounds("java-refactoring-error").is_some());
            assert!(cx.debug_bounds("java-refactoring-diff").is_some());
        }
        cx.dispatch_action(menu::SecondaryConfirm);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = dialog.read(cx);
            assert!(view.invalid.is_some());
            assert!(!view.saving && !view.can_apply());
            assert_eq!(buffer.read(cx).text(), declaration);
            assert_eq!(peer.read(cx).text(), caller);
        });
        assert_eq!(fs.write_count_for_path(root.join("dir/Order.java")), writes);
        let second_tab = cx.update(|window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_project_item::<crate::Editor>(
                    None,
                    peer.clone(),
                    false,
                    false,
                    true,
                    false,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = dialog.read(cx);
            assert!(view.can_apply(), "{:?} {:?}", view.error, view.invalid);
            assert_eq!(view.cursor, 0);
        });
        assert_eq!(fs.write_count_for_path(root.join("dir/Order.java")), writes);
        cx.update(|window, cx| {
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.remove_item(second_tab.entity_id(), false, false, window, cx)
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = dialog.read(cx);
            assert!(
                !view.can_apply(),
                "the preview cannot hold a closed editor open"
            );
        });
        cx.dispatch_action(menu::SecondaryConfirm);
        cx.run_until_parked();
        assert_eq!(fs.write_count_for_path(root.join("dir/Order.java")), writes);
        cx.dispatch_action(menu::Cancel);
        cx.update(|_, cx| {
            assert!(workspace.read(cx).active_modal::<Refactoring>(cx).is_none());
            assert_eq!(buffer.read(cx).text(), declaration);
        });
    }

    #[test]
    fn diff_blocks_preserve_all_lines_and_unterminated_utf8_tails() {
        assert!(diff_blocks("").is_empty());
        for count in [BLOCK_LINES - 1, BLOCK_LINES, BLOCK_LINES + 1, 8_193] {
            for suffix in ["", "-最后一行\t\u{1f980}"] {
                let diff = format!("{}{suffix}", "+调用();\r\n".repeat(count));
                let blocks = diff_blocks(&diff);
                assert_eq!(blocks.len(), diff.lines().count().div_ceil(BLOCK_LINES));
                let mut restored = String::new();
                for range in blocks {
                    let block = diff.get(range).expect("chunk boundaries must be UTF-8");
                    assert!((1..=BLOCK_LINES).contains(&block.lines().count()));
                    restored.push_str(block);
                }
                assert_eq!(restored, diff);
            }
        }
    }

    #[test]
    fn member_selection_toggles_while_a_destination_is_exclusive() {
        let mut selected = BTreeSet::from([0, 3]);
        select(&mut selected, 3, true);
        select(&mut selected, 2, true);
        assert_eq!(selected, BTreeSet::from([0, 2]));
        select(&mut selected, 1, false);
        select(&mut selected, 1, false);
        assert_eq!(selected, BTreeSet::from([1]));
        select(&mut selected, 2, false);
        assert_eq!(selected, BTreeSet::from([2]));
    }

    #[test]
    fn resource_preview_distinguishes_moves_from_text_edits_and_inverse_deletes() {
        let mut file = PreviewFile {
            old_path: None,
            new_path: Some("api/User.java".into()),
            module: Some("api".into()),
            diff: String::new(),
            edit_count: 0,
            annotations: Vec::new(),
            risks: Vec::new(),
            test_source: None,
            first_changed_line: None,
        };
        assert_eq!(file_description(&file).0, ui::t("Create"));
        file.old_path = file.new_path.clone();
        assert_eq!(file_description(&file).0, ui::t("Edit"));
        file.new_path = Some("api/Account.java".into());
        assert_eq!(
            file_description(&file),
            (
                ui::t("Move"),
                Color::Modified,
                "api/User.java → api/Account.java".into()
            )
        );
        file.new_path = None;
        assert_eq!(
            file_description(&file),
            (ui::t("Delete"), Color::Deleted, "api/User.java".into())
        );
    }
}
