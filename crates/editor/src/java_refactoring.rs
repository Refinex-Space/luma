use anyhow::Result;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ListAlignment,
    ListState, Role, ScrollHandle, Task, list,
};
use project::{
    Project,
    java_refactoring::{JavaPreview, PreviewFile, Step},
};
use std::{collections::BTreeSet, ops::Range};
use ui::{
    Checkbox, KeyBinding, Modal, ModalFooter, ModalHeader, TintColor, Tooltip, WithScrollbar,
    prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Workspace};

pub(crate) fn show(
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    request: Task<Result<Step>>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            if workspace.active_modal::<Refactoring>(cx).is_some() {
                return;
            }
            workspace.toggle_modal(window, cx, |window, cx| {
                let mut dialog = Refactoring {
                    project,
                    focus: cx.focus_handle(),
                    step: None,
                    pending: None,
                    saving: false,
                    error: None,
                    fields: Vec::new(),
                    field_scroll: ScrollHandle::new(),
                    selected: BTreeSet::new(),
                    cursor: 0,
                    rows: ListState::new(0, ListAlignment::Top, px(80.)),
                    blocks: Vec::new(),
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
    project: Entity<Project>,
    focus: FocusHandle,
    step: Option<Step>,
    pending: Option<Task<()>>,
    saving: bool,
    error: Option<String>,
    fields: Vec<Entity<InputField>>,
    field_scroll: ScrollHandle,
    selected: BTreeSet<usize>,
    cursor: usize,
    rows: ListState,
    blocks: Vec<Range<usize>>,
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
            DismissDecision::Dismiss(true)
        }
    }
}

impl Refactoring {
    fn load(&mut self, task: Task<Result<Step>>, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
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
        self.fields.clear();
        self.selected.clear();
        match &step {
            Step::Menu(_, candidates) => self
                .rows
                .reset_with_uniform_height(candidates.len(), px(32.)),
            Step::Input(_, form) => {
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
                self.reset_diff(preview);
            }
        }
        self.step = Some(step);
    }

    fn reset_diff(&mut self, preview: &JavaPreview) {
        let Some(file) = preview.files.get(self.cursor) else {
            self.error = Some(ui::t("No changes").to_owned());
            return;
        };
        self.blocks = diff_blocks(&file.diff);
        let notices = preview.warnings.len() + file.annotations.len();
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
        if let Some(field) = self.fields.first() {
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

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.saving {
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
                let values = self
                    .fields
                    .iter()
                    .map(|field| field.read(cx).text(cx))
                    .collect();
                request.submit(
                    form.clone(),
                    values,
                    self.selected.iter().copied().collect(),
                    cx,
                )
            }
            _ => return,
        };
        self.load(task, window, cx);
    }

    fn can_apply(&self) -> bool {
        self.pending.is_none()
            && !self.saving
            && self.error.is_none()
            && matches!(&self.step, Some(Step::Preview(preview)) if !preview.files.is_empty())
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if !self.can_apply() {
            return;
        }
        let Some(Step::Preview(preview)) = &self.step else {
            return;
        };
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
                        this.error = Some(ui::t(&error.to_string()).to_owned());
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
        let Some(Step::Preview(preview)) = &self.step else {
            return;
        };
        let next = self.cursor.saturating_add_signed(by);
        if next != self.cursor && next < preview.files.len() {
            let preview = preview.clone();
            self.cursor = next;
            self.reset_diff(&preview);
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if self.pending.is_some() || self.saving || modifiers.alt {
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

fn notice(message: impl Into<SharedString>, color: Color) -> Div {
    h_flex()
        .w_full()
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
            Label::new(message)
                .size(LabelSize::Small)
                .color(color)
                .flex_1(),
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
        if let Some(annotation) = file.annotations.get(index) {
            return notice(annotation.clone(), Color::Muted)
                .px_2()
                .py_1()
                .into_any_element();
        }
        let index = index - file.annotations.len();
        if let Some(warning) = preview.warnings.get(index) {
            return notice(warning.clone(), Color::Warning)
                .px_2()
                .py_1()
                .into_any_element();
        }
        let index = index - preview.warnings.len();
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
                (&candidate.title, Some(&candidate.kind), None)
            }
            Some(Step::Input(_, form)) => {
                let Some(label) = form.choices.get(index) else {
                    return div().into_any_element();
                };
                (label, None, Some(form.multiple))
            }
            Some(Step::Preview(preview)) => return self.diff_row(preview, index, cx),
            None => return div().into_any_element(),
        };
        let active = self.cursor == index && self.focus.is_focused(window);
        let checked = self.selected.contains(&index);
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
            .child(Label::new(label.clone()).flex_1())
            .when_some(kind.filter(|kind| !kind.is_empty()), |row, kind| {
                row.child(
                    Label::new(kind.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| this.activate(index, window, cx)))
            .into_any_element()
    }

    fn file_header(&self, preview: &JavaPreview, cx: &Context<Self>) -> Div {
        let Some(file) = preview.files.get(self.cursor) else {
            return div();
        };
        let (operation, color, path) = file_description(file);
        let affected = preview
            .files
            .iter()
            .filter_map(|item| item.module.as_deref())
            .collect::<BTreeSet<_>>()
            .len();
        let resources = preview
            .files
            .iter()
            .filter(|item| item.old_path != item.new_path)
            .count();
        let paths = preview
            .files
            .iter()
            .map(|file| {
                let (action, _, path) = file_description(file);
                format!("{action} · {path}")
            })
            .collect::<Vec<_>>();
        let panel = cx.weak_entity();
        let file_picker = ui::PopoverMenu::new("java-files")
            .trigger(
                Button::new(
                    "java-file-picker",
                    format!("{}  {} / {}", ui::t("File"), self.cursor + 1, paths.len()),
                )
                .disabled(self.saving)
                .label_size(LabelSize::Small)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (index, path) in paths.iter().enumerate() {
                        let panel = panel.clone();
                        menu = menu.entry(path.clone(), None, move |_, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |dialog, cx| {
                                    if !dialog.saving {
                                        dialog.change_file(
                                            index as isize - dialog.cursor as isize,
                                            cx,
                                        );
                                    }
                                });
                            }
                        });
                    }
                    menu
                }))
            });
        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(preview.title.clone()).truncate().flex_1())
                    .when(affected > 0, |row| {
                        row.child(
                            Label::new(format!("{} {}", ui::t("Modules"), affected))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(resources > 0, |row| {
                        row.child(
                            Label::new(format!("{} {}", ui::t("File operations"), resources))
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        )
                    })
                    .child(
                        IconButton::new("java-previous-file", IconName::ChevronLeft)
                            .disabled(self.saving || self.cursor == 0)
                            .aria_label(ui::t("Previous file"))
                            .tooltip(Tooltip::text(ui::t("Previous file")))
                            .on_click(cx.listener(|this, _, _, cx| this.change_file(-1, cx))),
                    )
                    .child(file_picker)
                    .child(
                        IconButton::new("java-next-file", IconName::ChevronRight)
                            .disabled(self.saving || self.cursor + 1 == preview.files.len())
                            .aria_label(ui::t("Next file"))
                            .tooltip(Tooltip::text(ui::t("Next file")))
                            .on_click(cx.listener(|this, _, _, cx| this.change_file(1, cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(operation).size(LabelSize::Small).color(color))
                    .child(
                        div()
                            .id("java-change-path")
                            .flex_1()
                            .min_w_0()
                            .tooltip(Tooltip::text(path.clone()))
                            .map(|slot| match (&file.old_path, &file.new_path) {
                                (Some(old), Some(new)) if old != new => slot.child(
                                    h_flex()
                                        .gap_1()
                                        .w_full()
                                        .child(
                                            div().min_w_0().flex_1().child(
                                                Label::new(old.clone())
                                                    .buffer_font(cx)
                                                    .size(LabelSize::Small)
                                                    .truncate_start(),
                                            ),
                                        )
                                        .child(Label::new("→").color(Color::Muted))
                                        .child(
                                            div().min_w_0().flex_1().child(
                                                Label::new(new.clone())
                                                    .buffer_font(cx)
                                                    .size(LabelSize::Small)
                                                    .truncate_start(),
                                            ),
                                        ),
                                ),
                                _ => slot.child(
                                    Label::new(path)
                                        .buffer_font(cx)
                                        .size(LabelSize::Small)
                                        .truncate_start(),
                                ),
                            }),
                    )
                    .when_some(file.module.as_ref(), |row, module| {
                        row.child(
                            Label::new(module.clone())
                                .size(LabelSize::Small)
                                .color(Color::Accent),
                        )
                    })
                    .child(
                        Label::new(if file.edit_count == 1 {
                            ui::t("1 edit").to_owned()
                        } else {
                            format!("{} {}", file.edit_count, ui::t("edits"))
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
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
                    body = body.child(Label::new(ui::t(
                        "JDT LS did not offer a refactoring for this selection.",
                    )));
                }
                after = Some(notice(
                    ui::t(
                        "Safe delete and package moves are unavailable without semantic support from JDT LS.",
                    ),
                    Color::Muted,
                ));
            }
            Some(Step::Input(request, form)) => {
                body = body.child(Label::new(request.title().to_owned()).truncate());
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
                body = body.child(self.file_header(preview, cx));
                after = Some(v_flex().gap_1()
                    .child(notice(ui::t("Unreported Spring, XML and configuration references will not be updated."), Color::Warning))
                    .child(notice(if preview.undo {
                        ui::t("This will undo the entire refactoring and save all affected files.")
                    } else {
                        ui::t("All affected files will be saved. Use java::UndoRefactoring to undo the entire change.")
                    }, Color::Muted)));
            }
            None => {}
        }
        if self.rows.item_count() > 0 {
            let review = matches!(self.step, Some(Step::Preview(..)));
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
                    .when(review, |panel| {
                        panel
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                    })
                    .when(!review, |panel| panel.role(Role::ListBox))
                    .vertical_scrollbar_for(&self.rows, window, cx)
                    .child(rows.size_full()),
            );
        }
        body.children(after)
            .when_some(self.error.as_ref(), |body, error| {
                body.child(
                    div()
                        .id("java-refactoring-error")
                        .role(Role::Alert)
                        .max_h(px(88.))
                        .overflow_y_scroll()
                        .child(notice(error.clone(), Color::Error)),
                )
            })
    }

    fn footer(&self, cx: &Context<Self>) -> ModalFooter {
        let mut controls = h_flex().gap_2();
        if self.saving {
            controls = controls.child(Label::new(ui::t("Saving…")).color(Color::Muted));
        } else {
            controls = controls.child(
                Button::new("java-refactoring-cancel", ui::t("Cancel"))
                    .key_binding(KeyBinding::for_action_in(&menu::Cancel, &self.focus, cx))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            );
            if self.pending.is_none() {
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

impl Render for Refactoring {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let review = matches!(self.step, Some(Step::Preview(..)));
        let height = match &self.step {
            Some(Step::Preview(..)) => 640.,
            Some(Step::Menu(_, actions)) => (174. + actions.len() as f32 * 32.).min(490.),
            Some(Step::Input(_, form)) => {
                (184. + self.fields.len() as f32 * 70. + form.choices.len() as f32 * 32.)
                    .clamp(280., 540.)
            }
            None => 190.,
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
            .headline(ui::t("Java Refactoring"))
            .when(review, |header| {
                header.child(Label::new(ui::t("Preview")).color(Color::Accent))
            });
        v_flex()
            .id("java-refactoring")
            .role(Role::Dialog)
            .aria_label(ui::t("Java Refactoring"))
            .key_context("JavaRefactoring")
            .track_focus(&self.focus)
            .w(px(if review { 920. } else { 620. }))
            .max_w(window.viewport_size().width * 0.94)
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
            .child(
                Modal::new("java-refactoring-modal", None)
                    .header(header)
                    .child(self.body(window, cx))
                    .footer(self.footer(cx)),
            )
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
