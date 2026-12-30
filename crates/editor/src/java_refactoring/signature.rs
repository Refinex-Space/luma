use crate::{Editor, EditorEvent, HighlightKey};
use anyhow::{Context as _, Result};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, InputPreference, KeystrokeEvent, Role,
    ScrollHandle, Subscription,
};
use project::java_refactoring::{
    Form, SignatureDraft, SignatureField, SignatureField::*, SignatureParameter,
};
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, IconPosition, PopoverMenuHandle, Tooltip,
    WithScrollbar, prelude::*, t,
};
use util::ResultExt as _;

pub(super) struct SignatureChanged;

impl EventEmitter<SignatureChanged> for SignatureEditor {}

struct Cell {
    editor: Entity<Editor>,
    _subscription: Subscription,
}

struct Row {
    original: SignatureParameter,
    parameter_type: Cell,
    name: Cell,
    default_value: Option<Cell>,
}

#[derive(Clone, Copy)]
enum Edit {
    Add,
    Remove,
    Up,
    Down,
    Reset,
}

impl Edit {
    const ALL: [Self; 5] = [Self::Add, Self::Remove, Self::Up, Self::Down, Self::Reset];

    fn details(self) -> (IconName, &'static str, &'static str) {
        match self {
            Self::Add => (IconName::Plus, t("Add parameter"), "Alt+="),
            Self::Remove => (IconName::Dash, t("Remove parameter"), "Alt+-"),
            Self::Up => (IconName::ArrowUp, t("Move parameter up"), "Alt+Up"),
            Self::Down => (IconName::ArrowDown, t("Move parameter down"), "Alt+Down"),
            Self::Reset => (IconName::RotateCcw, t("Reset signature"), ""),
        }
    }
}

pub(super) struct SignatureEditor {
    original: Option<SignatureDraft>,
    name: Cell,
    return_type: Cell,
    visibility: String,
    rows: Vec<Row>,
    selected: usize,
    scroll: ScrollHandle,
    focus: FocusHandle,
    visibility_focus: FocusHandle,
    visibility_menu: PopoverMenuHandle<ContextMenu>,
    buttons: [FocusHandle; Edit::ALL.len()],
}

impl Cell {
    fn new(text: &str, window: &mut Window, cx: &mut Context<SignatureEditor>) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.show_local_selections = false;
            if !text.is_empty() {
                editor.set_text(text, window, cx);
                editor.select_all(&Default::default(), window, cx);
            }
            editor
        });
        let subscription = cx.subscribe(&editor, |this, editor, event, cx| {
            match event {
                EditorEvent::BufferEdited => cx.emit(SignatureChanged),
                EditorEvent::Focused => {
                    editor.update(cx, |editor, cx| {
                        editor.show_local_selections = true;
                        cx.notify();
                    });
                    if let Some(index) = this.rows.iter().position(|row| {
                        row.parameter_type.editor == editor
                            || row.name.editor == editor
                            || row
                                .default_value
                                .as_ref()
                                .is_some_and(|value| value.editor == editor)
                    }) {
                        this.selected = index;
                        this.scroll.scroll_to_item(index);
                    }
                }
                EditorEvent::Blurred => editor.update(cx, |editor, cx| {
                    editor.show_local_selections = false;
                    cx.notify();
                }),
                _ => return,
            }
            cx.notify();
        });
        Self {
            editor,
            _subscription: subscription,
        }
    }

    fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }

    fn focused(&self, window: &Window, cx: &App) -> bool {
        self.editor.focus_handle(cx).is_focused(window)
    }

    fn render(
        &self,
        label: &'static str,
        error: Option<&'static str>,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        h_flex()
            .id(("signature-cell", self.editor.entity_id()))
            .role(Role::TextInput)
            .aria_label(label)
            .aria_value(self.text(cx))
            .on_a11y_action(gpui::AccessibleAction::SetValue, {
                let editor = self.editor.clone();
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::Value(value)) = data {
                        editor.update(cx, |editor, cx| {
                            editor.set_text(value.to_string(), window, cx)
                        });
                    }
                }
            })
            .track_focus(&self.editor.focus_handle(cx).tab_index(0).tab_stop(true))
            .flex_1()
            .min_w_0()
            .h_8()
            .px_2()
            .border_1()
            .rounded_md()
            .border_color(colors.border_variant)
            .bg(colors.editor_background)
            .focus(|style| style.border_color(colors.border_focused))
            .when_some(error, |cell, message| {
                cell.aria_description(message)
                    .border_color(cx.theme().status().error_border)
            })
            .child(self.editor.clone())
    }
}

impl Row {
    fn new(
        parameter: &SignatureParameter,
        window: &mut Window,
        cx: &mut Context<SignatureEditor>,
    ) -> Self {
        Self {
            original: parameter.clone(),
            parameter_type: Cell::new(&parameter.parameter_type, window, cx),
            name: Cell::new(&parameter.name, window, cx),
            default_value: parameter
                .original_index
                .is_none()
                .then(|| Cell::new(&parameter.default_value, window, cx)),
        }
    }

    fn read(&self, cx: &App) -> SignatureParameter {
        SignatureParameter {
            original_index: self.original.original_index,
            parameter_type: self.parameter_type.text(cx),
            name: self.name.text(cx),
            default_value: self
                .default_value
                .as_ref()
                .map_or_else(|| self.original.default_value.clone(), |cell| cell.text(cx)),
        }
    }
}

impl SignatureEditor {
    pub(super) fn new(form: &Form, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let draft = form.signature();
        Self {
            original: draft.cloned(),
            name: Cell::new(draft.map_or("", |draft| &draft.name), window, cx),
            return_type: Cell::new(draft.map_or("", |draft| &draft.return_type), window, cx),
            visibility: draft.map_or_else(String::new, |draft| draft.visibility.clone()),
            rows: draft
                .into_iter()
                .flat_map(|draft| &draft.parameters)
                .map(|row| Row::new(row, window, cx))
                .collect(),
            selected: 0,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            visibility_focus: cx.focus_handle(),
            visibility_menu: PopoverMenuHandle::default(),
            buttons: std::array::from_fn(|_| cx.focus_handle()),
        }
    }

    fn draft(&self, cx: &App) -> Option<SignatureDraft> {
        let mut draft = self.original.clone()?;
        draft.name = self.name.text(cx);
        draft.return_type = self.return_type.text(cx);
        draft.visibility = self.visibility.clone();
        draft.parameters = self.rows.iter().map(|row| row.read(cx)).collect();
        Some(draft)
    }

    pub(super) fn apply_to(&self, form: &mut Form, cx: &App) -> Result<()> {
        form.set_signature(
            self.draft(cx)
                .context(t("Check the Java refactoring inputs"))?,
        )
    }

    pub(super) fn has_field_error(&self, cx: &App) -> bool {
        self.draft(cx)
            .is_some_and(|draft| draft.validation_error().is_some())
    }

    fn cell(&self, field: SignatureField) -> Option<&Cell> {
        match field {
            Name => Some(&self.name),
            ReturnType => Some(&self.return_type),
            Visibility => None,
            ParameterType(index) => Some(&self.rows.get(index)?.parameter_type),
            ParameterName(index) => Some(&self.rows.get(index)?.name),
            DefaultValue(index) => self.rows.get(index)?.default_value.as_ref(),
        }
    }

    fn focus_field(&self, field: SignatureField, window: &mut Window, cx: &mut App) {
        if let Some(cell) = self.cell(field) {
            window.focus(&cell.editor.focus_handle(cx), cx);
        } else {
            window.focus(&self.visibility_focus, cx);
        }
        if let ParameterType(index) | ParameterName(index) | DefaultValue(index) = field {
            self.scroll.scroll_to_item(index);
        }
    }

    pub(super) fn focus_first(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.draft(cx) else { return };
        let first = if draft.is_constructor() {
            Visibility
        } else {
            Name
        };
        self.focus_field(
            draft.validation_error().map_or(first, |error| error.0),
            window,
            cx,
        );
    }

    fn enabled(&self, edit: Edit, cx: &App) -> bool {
        match edit {
            Edit::Add => self.rows.len() < SignatureDraft::MAX_PARAMETERS,
            Edit::Remove => self.selected < self.rows.len(),
            Edit::Up => self.selected > 0 && self.selected < self.rows.len(),
            Edit::Down => self.selected + 1 < self.rows.len(),
            Edit::Reset => self.draft(cx) != self.original,
        }
    }

    fn edit(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled(edit, cx) {
            return;
        }
        match edit {
            Edit::Add => {
                // Preserve a valid trailing vararg while the user fills the new row.
                let varargs = self
                    .rows
                    .last()
                    .is_some_and(|row| row.parameter_type.text(cx).trim_end().ends_with("..."));
                self.selected = self.rows.len() - usize::from(varargs);
                let row = Row::new(&SignatureParameter::default(), window, cx);
                self.rows.insert(self.selected, row);
                self.focus_field(ParameterType(self.selected), window, cx);
            }
            Edit::Remove => {
                self.rows.remove(self.selected);
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
                if self.rows.is_empty() {
                    self.focus_first(window, cx);
                } else {
                    self.focus_field(ParameterType(self.selected), window, cx);
                }
            }
            Edit::Up | Edit::Down => {
                let target = if matches!(edit, Edit::Up) {
                    self.selected - 1
                } else {
                    self.selected + 1
                };
                let moved = self.rows.get(self.selected);
                let column = if moved.is_some_and(|row| row.name.focused(window, cx)) {
                    ParameterName(target)
                } else if moved
                    .and_then(|row| row.default_value.as_ref())
                    .is_some_and(|cell| cell.focused(window, cx))
                {
                    DefaultValue(target)
                } else {
                    ParameterType(target)
                };
                self.rows.swap(self.selected, target);
                self.selected = target;
                self.focus_field(column, window, cx);
            }
            Edit::Reset => {
                let Some(draft) = &self.original else { return };
                self.name = Cell::new(&draft.name, window, cx);
                self.return_type = Cell::new(&draft.return_type, window, cx);
                self.visibility = draft.visibility.clone();
                self.rows = draft
                    .parameters
                    .iter()
                    .map(|row| Row::new(row, window, cx))
                    .collect();
                self.selected = 0;
                self.scroll.scroll_to_item(0);
                self.focus_first(window, cx);
            }
        }
        cx.emit(SignatureChanged);
        cx.notify();
    }

    fn fields(&self) -> impl Iterator<Item = SignatureField> + '_ {
        let constructor = self
            .original
            .as_ref()
            .is_some_and(SignatureDraft::is_constructor);
        [
            (!constructor).then_some(Name),
            Some(Visibility),
            (!constructor).then_some(ReturnType),
        ]
        .into_iter()
        .flatten()
        .chain(self.rows.iter().enumerate().flat_map(|(index, row)| {
            [
                Some(ParameterType(index)),
                Some(ParameterName(index)),
                row.default_value.as_ref().map(|_| DefaultValue(index)),
            ]
            .into_iter()
            .flatten()
        }))
    }

    fn cycle(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let handles = self
            .fields()
            .map(|field| {
                self.cell(field).map_or_else(
                    || self.visibility_focus.clone(),
                    |cell| cell.editor.focus_handle(cx),
                )
            })
            .chain(
                Edit::ALL
                    .into_iter()
                    .zip(&self.buttons)
                    .filter(|(edit, _)| self.enabled(*edit, cx))
                    .map(|(_, handle)| handle.clone()),
            )
            .collect::<Vec<_>>();
        let current = handles
            .iter()
            .position(|handle| handle.is_focused(window))
            .unwrap_or_default();
        let next = if backwards {
            current + handles.len() - 1
        } else {
            current + 1
        } % handles.len();
        if let Some(handle) = handles.get(next) {
            window.focus(handle, cx);
        }
    }

    fn key(&mut self, event: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if modifiers.control
            || modifiers.platform
            || window.has_pending_keystrokes()
            || event.input_preference == InputPreference::CharacterInput
            || self.visibility_menu.is_deployed()
            || !self.focus.contains_focused(window, cx)
            || !matches!(
                key,
                "tab" | "up" | "down" | "space" | "insert" | "=" | "+" | "-"
            )
        {
            return;
        }
        let field = self.fields().find(|&field| {
            self.cell(field)
                .is_some_and(|cell| cell.focused(window, cx))
        });
        if field
            .and_then(|field| self.cell(field))
            .is_some_and(|cell| {
                cell.editor
                    .read(cx)
                    .text_highlights(HighlightKey::InputComposition, cx)
                    .is_some_and(|(_, ranges)| !ranges.is_empty())
            })
        {
            return;
        }
        match (modifiers.alt, key) {
            (false, "tab") => self.cycle(modifiers.shift, window, cx),
            (true, "=" | "+" | "insert") => self.edit(Edit::Add, window, cx),
            (true, "-") => self.edit(Edit::Remove, window, cx),
            (_, _) if modifiers.shift => return,
            (true, "up") => self.edit(Edit::Up, window, cx),
            (true, "down") => self.edit(Edit::Down, window, cx),
            (false, "space" | "up" | "down") if self.visibility_focus.is_focused(window) => {
                self.visibility_menu.show(window, cx);
            }
            (false, "space") => {
                let Some((edit, _)) = Edit::ALL
                    .into_iter()
                    .zip(&self.buttons)
                    .find(|(_, handle)| handle.is_focused(window))
                else {
                    return;
                };
                self.edit(edit, window, cx);
            }
            (false, "up" | "down") if !self.rows.is_empty() => {
                let index = match field {
                    Some(ParameterType(index) | ParameterName(index) | DefaultValue(index)) => {
                        if key == "up" {
                            index.saturating_sub(1)
                        } else {
                            (index + 1).min(self.rows.len() - 1)
                        }
                    }
                    _ => self.selected,
                };
                let target = match field {
                    Some(ParameterName(_)) => ParameterName(index),
                    Some(DefaultValue(_)) if self.cell(DefaultValue(index)).is_some() => {
                        DefaultValue(index)
                    }
                    _ => ParameterType(index),
                };
                self.focus_field(target, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn visibility(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let options = ["public", "protected", "", "private"];
        let label = |modifier: &'static str| {
            if modifier.is_empty() {
                t("Package-private")
            } else {
                modifier
            }
        };
        let owner = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for modifier in options {
                let owner = owner.clone();
                menu = menu.toggleable_entry(
                    label(modifier),
                    self.visibility == modifier,
                    IconPosition::End,
                    None,
                    move |window, cx| {
                        owner
                            .update(cx, |this, cx| {
                                if this.visibility != modifier {
                                    this.visibility = modifier.to_owned();
                                    cx.emit(SignatureChanged);
                                }
                                window.focus(&this.visibility_focus, cx);
                                cx.notify();
                            })
                            .log_err();
                    },
                );
            }
            menu
        });
        let selected = options
            .into_iter()
            .find(|value| *value == self.visibility)
            .unwrap_or_default();
        div()
            .id("signature-visibility")
            .track_focus(&self.visibility_focus)
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(gpui::transparent_black())
            .focus(|field| field.border_color(cx.theme().colors().border_focused))
            .child(
                DropdownMenu::new("signature-access", label(selected), menu)
                    .handle(self.visibility_menu.clone())
                    .aria_label(t("Visibility"))
                    .style(DropdownStyle::Outlined)
                    .trigger_size(ButtonSize::Large)
                    .full_width(true),
            )
    }
}

impl Render for SignatureEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(draft) = self.draft(cx) else {
            return div();
        };
        // Tab and Alt+Arrow have editor and workspace bindings that run before raw key events.
        let handle = window.window_handle();
        let keys = cx.listener(move |this, event: &KeystrokeEvent, window, cx| {
            if handle == window.window_handle() {
                this.key(event, window, cx);
            }
        });
        window.use_keyed_state(("signature-keys", cx.entity_id()), cx, |_, cx| {
            cx.intercept_keystrokes(keys)
        });

        let error = draft.validation_error();
        let message = |field| {
            error
                .filter(|(target, _)| *target == field)
                .map(|(_, text)| text)
        };
        let short = window.viewport_size().height < px(550.);
        let constructor = draft.is_constructor();
        let heading = |label| Label::new(label).size(LabelSize::Small).color(Color::Muted);
        let method = h_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(heading(if constructor {
                        t("Constructor")
                    } else {
                        t("Name")
                    }))
                    .child(h_flex().w_full().h_8().min_w_0().map(|field| {
                        if constructor {
                            field.child(Label::new(draft.name.clone()).buffer_font(cx).truncate())
                        } else {
                            field.child(self.name.render(t("Name"), message(Name), cx))
                        }
                    })),
            )
            .child(
                v_flex()
                    .w(rems(9.))
                    .gap_1()
                    .child(heading(t("Visibility")))
                    .child(self.visibility(window, cx)),
            )
            .when(!constructor, |header| {
                header.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(heading(t("Return type")))
                        .child(
                            h_flex()
                                .w_full()
                                .h_8()
                                .min_w_0()
                                .child(self.return_type.render(
                                    t("Return type"),
                                    message(ReturnType),
                                    cx,
                                )),
                        ),
                )
            });

        let toolbar = h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .child(Label::new(t("Parameters")))
            .child(div().flex_1())
            .children(Edit::ALL.into_iter().zip(&self.buttons).enumerate().map(
                |(index, (edit, focus))| {
                    let (icon, label, shortcut) = edit.details();
                    IconButton::toolbar(("java-signature-action", index), icon, label)
                        .track_focus(focus)
                        .disabled(!self.enabled(edit, cx))
                        .when(!shortcut.is_empty(), |button| {
                            button
                                .aria_keyshortcuts(shortcut)
                                .tooltip(Tooltip::text(format!("{label}  {shortcut}")))
                        })
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.edit(edit, window, cx)),
                        )
                },
            ));

        let theme = cx.theme().clone();
        let colors = theme.colors();
        let table_row = || h_flex().w_full().min_w_0().flex_none().px_1().gap_1();
        let call_default = t("Call site default");
        let headers = table_row()
            .id("signature-headings")
            .role(Role::Row)
            .py_0p5()
            .bg(colors.element_background)
            .children(
                [t("Type"), t("Name"), call_default]
                    .into_iter()
                    .enumerate()
                    .map(|(index, label)| {
                        div()
                            .id(("signature-column", index))
                            .role(Role::ColumnHeader)
                            .px_2()
                            .min_w_0()
                            .flex_1()
                            .child(heading(label).truncate())
                    }),
            );
        let rows = v_flex()
            .id("java-signature-rows")
            .debug_selector(|| "java-signature-rows".into())
            .w_full()
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.rows.is_empty(), |rows| {
                rows.justify_center()
                    .items_center()
                    .child(heading(t("No parameters")))
            })
            .children(self.rows.iter().enumerate().map(|(index, row)| {
                let selected = self.selected == index;
                table_row()
                    .id(("java-signature-row", index))
                    .debug_selector(move || format!("java-signature-row-{index}"))
                    .role(Role::Row)
                    .aria_selected(selected)
                    .aria_label(format!("{} {}", t("Parameter"), index + 1))
                    .py_1()
                    .when(selected, |row| row.bg(colors.element_selected))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.selected != index {
                            this.focus_field(ParameterType(index), window, cx);
                        }
                    }))
                    .child(
                        row.parameter_type
                            .render(t("Type"), message(ParameterType(index)), cx),
                    )
                    .child(
                        row.name
                            .render(t("Name"), message(ParameterName(index)), cx),
                    )
                    .map(|element| {
                        if let Some(value) = &row.default_value {
                            element.child(value.render(
                                call_default,
                                message(DefaultValue(index)),
                                cx,
                            ))
                        } else {
                            element.child(h_flex().min_w_0().flex_1().px_2().map(|cell| {
                                if row.original.default_value.is_empty() {
                                    cell.child(
                                        Icon::new(IconName::Dash)
                                            .size(IconSize::Small)
                                            .color(Color::Muted),
                                    )
                                } else {
                                    cell.child(
                                        Label::new(row.original.default_value.clone())
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    )
                                }
                            }))
                        }
                    })
            }))
            // The scrollbar adds a child. Keep it after every indexed parameter row.
            .vertical_scrollbar_for(&self.scroll, window, cx);
        let table = v_flex()
            .id("java-signature-parameters")
            .role(Role::Table)
            .aria_label(t("Parameters"))
            .w_full()
            .min_h_8()
            .flex_1()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(colors.border_variant)
            .child(headers)
            .child(rows);

        let preview = draft.preview();
        let preview_label = t("Signature preview");
        v_flex()
            .w_full()
            .min_w_0()
            .min_h_0()
            .flex_1()
            .gap(if short { px(4.) } else { px(8.) })
            .child(
                v_flex()
                    .id("java-signature")
                    .track_focus(&self.focus)
                    .tab_group()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .gap(if short { px(4.) } else { px(8.) })
                    .child(method)
                    .child(toolbar)
                    .child(table)
                    .when_some(error, |body, (_, message)| {
                        body.child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                    })
                    .when(!short, |body| body.child(heading(preview_label)))
                    .child(
                        div()
                            .id("java-signature-preview")
                            .role(Role::Label)
                            .aria_label(preview_label)
                            .w_full()
                            .min_w_0()
                            .max_h(if short { rems(2.75) } else { rems(4.5) })
                            .overflow_y_scroll()
                            .font_buffer(cx)
                            .text_ui(cx)
                            .whitespace_normal()
                            .child(preview),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_tests::init_test;
    use gpui::TestAppContext;
    use serde_json::json;

    fn form(constructor: bool) -> Form {
        let name = if constructor { "Account" } else { "find" };
        Form::test_signature(
            lsp::CodeActionParams {
                text_document: lsp::TextDocumentIdentifier {
                    uri: lsp::Uri::from_file_path(util::path!("/project/Account.java")).expect("uri"),
                },
                range: Default::default(),
                context: Default::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            json!({
                "methodIdentifier":format!("=project/src<{{Account.java[Account~{name}~I~[QString;"),
                "methodName":name, "modifier":"public", "returnType":"void",
                "parameters":[
                    {"type":"int","name":"id","originalIndex":0,"defaultValue":""},
                    {"type":"String...","name":"tags","originalIndex":1,"defaultValue":""}
                ],
                "exceptions":[]
            }),
        ).expect("signature")
    }

    #[gpui::test]
    fn signature_keyboard_preserves_original_arguments_and_recovers_field_errors(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        let mut form = form(false);
        let (view, cx) = cx.add_window_view(|window, cx| SignatureEditor::new(&form, window, cx));
        view.update_in(cx, |view, window, cx| view.focus_first(window, cx));
        cx.simulate_input("lookup");
        cx.simulate_keystrokes("tab tab tab tab");
        cx.simulate_input("key");
        cx.simulate_keystrokes("alt-insert");
        cx.simulate_input("Map<String, Integer>");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("options");
        view.update_in(cx, |view, window, cx| {
            assert!(view.has_field_error(cx));
            assert!(view.apply_to(&mut form, cx).is_err());
            view.focus_first(window, cx);
            assert!(
                view.cell(DefaultValue(1))
                    .expect("new argument")
                    .focused(window, cx)
            );
        });
        cx.simulate_input("Map.of(\"x,y\", 1)");
        cx.simulate_keystrokes("alt-up shift-tab");
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.cell(ParameterName(0))
                    .expect("name")
                    .focused(window, cx)
            );
            assert!(!view.has_field_error(cx));
            view.apply_to(&mut form, cx).expect("valid draft");
        });
        let draft = form.signature().expect("signature");
        assert_eq!(
            draft.preview(),
            "public void lookup(Map<String, Integer> options, int key, String... tags)"
        );
        let new = draft.parameters.first().expect("added");
        assert_eq!(new.default_value, "Map.of(\"x,y\", 1)");
        assert_eq!(new.original_index, None);
        cx.simulate_keystrokes("alt-down alt--");
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.cell(ParameterType(1))
                    .expect("tags")
                    .focused(window, cx)
            );
            view.apply_to(&mut form, cx).expect("after deletion");
        });
        assert_eq!(
            form.signature().expect("signature").preview(),
            "public void lookup(int key, String... tags)"
        );
    }

    #[gpui::test]
    fn signature_visibility_and_toolbar_emit_only_edits(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let form = form(false);
        let (view, cx) = cx.add_window_view(|window, cx| SignatureEditor::new(&form, window, cx));
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let changes = changes.clone();
            cx.subscribe(&view, move |_, _: &SignatureChanged, _| {
                changes.set(changes.get() + 1);
            })
        });
        view.update_in(cx, |view, window, cx| view.focus_first(window, cx));
        cx.simulate_keystrokes("tab space");
        // PopoverMenu focuses its contents after deferred layout.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert!(view.read_with(cx, |view, _| view.visibility_menu.is_deployed()));
        assert!(cx.update(|window, cx| view.read(cx).visibility_menu.is_focused(window, cx)));
        assert_eq!(changes.get(), 0);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.visibility, "protected");
            assert!(view.visibility_focus.is_focused(window));
            assert_eq!(
                view.draft(cx).expect("method").preview(),
                "protected void find(int id, String... tags)"
            );
        });
        assert_eq!(changes.get(), 1);
        cx.simulate_accessibility_activation();
        let aria =
            cx.update(|window, _| window.debug_a11y_tree_json().expect("parameter controls"));
        assert!(aria.contains(t("Add parameter")) && aria.contains(t("Remove parameter")));
        #[cfg(debug_assertions)]
        {
            let add = cx.debug_bounds("ICON-Plus").expect("add parameter");
            cx.simulate_click(add.center(), Default::default());
            let remove = cx.debug_bounds("ICON-Dash").expect("remove parameter");
            cx.simulate_click(remove.center(), Default::default());
        }
        #[cfg(not(debug_assertions))]
        {
            let buttons = view.read_with(cx, |view, _| view.buttons.clone());
            for handle in buttons.iter().take(2) {
                cx.update(|window, cx| window.focus(handle, cx));
                cx.simulate_keystrokes("space");
            }
        }
        assert_eq!(changes.get(), 3);
        assert_eq!(view.read_with(cx, |view, _| view.rows.len()), 2);
    }

    #[gpui::test]
    fn signature_short_table_reveals_new_rows_and_first_invalid_field(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let form = form(false);
        let (view, cx) = cx.add_window_view(|window, cx| SignatureEditor::new(&form, window, cx));
        cx.simulate_resize(gpui::size(px(410.), px(230.)));
        view.update_in(cx, |view, window, cx| view.focus_first(window, cx));
        for _ in 0..8 {
            cx.simulate_keystrokes("alt-insert");
        }
        let scroll = view.read_with(cx, |view, _| view.scroll.clone());
        let viewport = scroll.bounds();
        let measured = |index| {
            let mut row = scroll.bounds_for_item(index).expect("parameter row");
            row.origin += scroll.offset();
            row
        };
        let last = measured(8);
        #[cfg(debug_assertions)]
        {
            assert_eq!(
                viewport,
                cx.debug_bounds("java-signature-rows")
                    .expect("table viewport")
            );
            assert_eq!(
                last,
                cx.debug_bounds("java-signature-row-8").expect("new row")
            );
        }
        assert!(
            last.top() >= viewport.top() && last.bottom() <= viewport.bottom(),
            "{last:?} outside {viewport:?}"
        );
        assert!(last.left() >= px(0.) && last.right() <= px(410.));
        view.update_in(cx, |view, window, cx| view.focus_first(window, cx));
        cx.run_until_parked();
        let first = measured(1);
        #[cfg(debug_assertions)]
        assert_eq!(
            first,
            cx.debug_bounds("java-signature-row-1")
                .expect("first error")
        );
        assert!(
            first.top() >= viewport.top() && first.bottom() <= viewport.bottom(),
            "{first:?} outside {viewport:?}"
        );
    }

    #[gpui::test]
    fn signature_constructor_skips_locked_fields_and_resets_all_rows(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut form = form(true);
        let (view, cx) = cx.add_window_view(|window, cx| SignatureEditor::new(&form, window, cx));
        view.update_in(cx, |view, window, cx| {
            view.focus_first(window, cx);
            assert!(view.visibility_focus.is_focused(window));
        });
        cx.simulate_keystrokes("tab down alt-- alt--");
        view.update_in(cx, |view, window, cx| {
            assert!(view.visibility_focus.is_focused(window));
            view.apply_to(&mut form, cx).expect("removed parameters");
            assert_eq!(
                form.signature().expect("signature").preview(),
                "public Account()"
            );
            view.edit(Edit::Reset, window, cx);
            assert_eq!(view.draft(cx), view.original);
            assert!(!view.has_field_error(cx));
            assert!(view.apply_to(&mut form, cx).is_err());
        });
    }
}
