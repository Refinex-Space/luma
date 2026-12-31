use super::*;
use gpui::{DismissEvent, EventEmitter, MouseDownEvent};
use settings::{
    CondaManager, Formatter, FormatterList, LanguageServerFormatterSpecifier, ModifiersContent,
    TerminalLineHeight, VenvSettings,
};
use std::cell::OnceCell;

#[cfg(test)]
mod tests;

pub(super) fn register(renderer: &mut SettingFieldRenderer) {
    renderer
        .add_basic_renderer::<FormatterList>(control::<Formatters>)
        .add_basic_renderer::<VenvSettings>(control::<Environment>)
        .add_basic_renderer::<TerminalLineHeight>(control::<LineHeight>)
        .add_basic_renderer::<ModifiersContent>(control::<ModifiersContent>);
}

type Checked<T> = Result<T, &'static str>;

trait Choice: Sized + 'static {
    type Value: Clone + Default + PartialEq + Send + 'static;

    fn summary(value: &Self::Value) -> SharedString;
    fn editable(value: &Self::Value, _explicit: bool) -> Self::Value {
        value.clone()
    }
    fn new(value: Self::Value, saved: Option<Self::Value>) -> Self;
    fn value(&self, cx: &App) -> Checked<Self::Value>;
    fn header_action(_: &mut Context<Panel<Self>>) -> Option<AnyElement> {
        None
    }
    fn controls(&self, window: &mut Window, cx: &mut Context<Panel<Self>>) -> AnyElement;
}

#[derive(PartialEq)]
struct ChoiceValue<T> {
    source: settings::SettingsFile,
    explicit: bool,
    value: Option<T>,
}

fn choice_value<C: Choice>(
    changes: &SettingsChanges,
    field: SettingField<C::Value>,
    file: &SettingsUiFile,
    cx: &App,
) -> ChoiceValue<C::Value> {
    let (source, value) = changes.value(file, field.pick, cx);
    // Personal settings, preview and profiles share a physical file. A value
    // inherited from that file does not belong to the selected layer.
    let explicit = changes
        .content(file, cx)
        .and_then(|content| field.explicit_value(content))
        .is_some();
    ChoiceValue {
        source,
        explicit,
        value: value.map(|value| C::editable(value, explicit)),
    }
}

fn open_choice<C: Choice>(
    title: &'static str,
    field: SettingField<C::Value>,
    file: SettingsUiFile,
    language: Option<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<Panel<C>>> {
    let owner = window.root::<SettingsWindow>().flatten()?;
    let read = {
        let file = file.clone();
        let language = language.clone();
        move |settings: &SettingsWindow, cx: &App| {
            if settings.changes.saving
                || file.is_server()
                || settings.current_file != file
                || settings.current_language() != language
                || (matches!(
                    file,
                    SettingsUiFile::Layer(UserSettingsLayer::Profile { .. })
                ) && file.persisted(cx).is_none())
            {
                return None;
            }
            // An unsaved draft can mask a reload of the same stored field.
            Some(with_language(language.clone(), || {
                (
                    choice_value::<C>(&settings.changes, field, &file, cx),
                    choice_value::<C>(&SettingsChanges::default(), field, &file, cx),
                )
            }))
        }
    };
    let (visible, stored) = read(owner.read(cx), cx)?;
    let can_reset = visible.explicit;
    let saved = if can_reset && stored.explicit {
        stored.value.clone()
    } else {
        None
    };
    let form = C::new(visible.value.clone().unwrap_or_default(), saved);
    let owner = owner.downgrade();
    let write = move |value: Option<C::Value>, window: &mut Window, cx: &mut App| {
        let stale = ui::t("Settings changed. Reopen this list.");
        let settings = window
            .root::<SettingsWindow>()
            .flatten()
            .filter(|settings| settings.downgrade() == owner)
            .ok_or(stale)?;
        settings.update(cx, |settings, cx| {
            let (now, persisted) = read(settings, cx).ok_or(stale)?;
            if now != visible || persisted != stored || (value.is_none() && !can_reset) {
                return Err(stale);
            }
            if value.as_ref() == Some(visible.value.as_ref().unwrap_or(&C::Value::default())) {
                return Ok(());
            }
            // Deferring the write would allow another edit between validation
            // and staging, even if the settings window itself never closed.
            telemetry::event!("Settings Change", setting = field.json_path, type = file.setting_type());
            with_language(language.clone(), || {
                settings.stage_field(file.clone(), field.json_path, |content, app| {
                    (field.write)(content, value, app)
                }, cx);
            });
            Ok(())
        })
    };
    Some(cx.new(|cx| Panel::<C> {
        title,
        form,
        write: Box::new(write),
        can_reset,
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        error: None,
    }))
}

fn control<C: Choice>(
    changes: &SettingsChanges,
    field: SettingField<C::Value>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, value) = changes.value(&file, field.pick, cx);
    let path = field.json_path.unwrap_or("choice");
    let language = capture_language();
    let handle = ui::PopoverMenuHandle::<Panel<C>>::default();
    let label = C::summary(value.unwrap_or(&C::Value::default()));
    let trigger = render_picker_trigger_button("choice-trigger".into(), label.clone())
        .aria_label(title)
        .aria_description(description)
        .aria_value(label)
        .disabled(changes.saving || file.is_server())
        .truncate(true)
        .width(px(146.));
    let picker = PopoverMenu::new(path)
        .trigger(wire_picker_trigger_a11y(trigger, handle.clone()))
        .with_handle(handle)
        .anchor(gpui::Anchor::TopRight)
        .attach(gpui::Anchor::BottomRight)
        .menu(move |window, cx| {
            open_choice::<C>(title, field, file.clone(), language.clone(), window, cx)
        });
    div()
        .debug_selector(move || format!("settings-choice-{path}"))
        .flex_none()
        .child(picker)
        .into_any_element()
}

struct Panel<C: Choice> {
    title: &'static str,
    form: C,
    write: Box<dyn Fn(Option<C::Value>, &mut Window, &mut App) -> Checked<()>>,
    can_reset: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    error: Option<&'static str>,
}

impl<C: Choice> EventEmitter<DismissEvent> for Panel<C> {}

impl<C: Choice> Focusable for Panel<C> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl<C: Choice> Panel<C> {
    fn confirm(&mut self, reset: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let value = if reset {
            None
        } else {
            match self.form.value(cx) {
                Ok(value) => Some(value),
                Err(message) => {
                    self.error = Some(message);
                    cx.notify();
                    return false;
                }
            }
        };
        if let Err(message) = (self.write)(value, window, cx) {
            self.error = Some(message);
            cx.notify();
            return false;
        }
        cx.emit(DismissEvent);
        true
    }

    fn change(&mut self, edit: impl FnOnce(&mut C), cx: &mut Context<Self>) {
        self.error = None;
        edit(&mut self.form);
        cx.notify();
    }

    fn cycle(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if backwards {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if !self.focus.contains_focused(window, cx) {
            window.focus(&self.focus, cx);
            window.focus_next(cx);
        }
    }
}

impl<C: Choice> Render for Panel<C> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        let body = self.form.controls(window, cx);
        let title = Label::new(self.title).weight(gpui::FontWeight::MEDIUM);
        let heading = if let Some(action) = C::header_action(cx) {
            h_flex()
                .w_full()
                .flex_none()
                .gap_2()
                .child(div().flex_1().min_w_0().child(title.truncate()))
                .child(action)
                .into_any_element()
        } else {
            title.into_any_element()
        };
        v_flex()
            .id("settings-choice-panel")
            .debug_selector(|| "settings-choice-panel".into())
            .key_context("SettingsChoice")
            .role(Role::Dialog)
            .aria_label(self.title)
            .track_focus(&self.focus)
            .tab_group()
            .w((size.width - px(24.)).min(px(426.)))
            .elevation_3(cx)
            .p_3()
            .gap_2()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                if this.error.is_some() {
                    window.prevent_default();
                    cx.stop_propagation();
                } else {
                    cx.emit(DismissEvent);
                }
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|_, _: &workspace::CloseWindow, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.focus.is_focused(window)
                    || window
                        .context_stack()
                        .iter()
                        .any(|context| context.contains("Editor"))
                {
                    this.confirm(false, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ApplySettings, window, cx| {
                if this.confirm(false, window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &AcceptSettings, window, cx| {
                if this.confirm(false, window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, _: &menu::SelectNext, window, cx| this.cycle(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.cycle(true, window, cx)
            }))
            .child(heading)
            .child(
                div()
                    .id("choice-options")
                    .max_h((size.height - px(180.)).min(px(450.)))
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(body)
                    .vertical_scrollbar_for(&self.scroll, window, cx),
            )
            .when_some(self.error, |panel, message| {
                panel.child(
                    div()
                        .id("choice-error")
                        .role(Role::Alert)
                        .aria_label(message)
                        .child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        ),
                )
            })
            .child(Divider::horizontal())
            .child(
                h_flex()
                    .gap_2()
                    .when(self.can_reset, |row| {
                        row.child(
                            Button::new("choice-reset", ui::t("Reset to Default"))
                                .tab_index(0_isize)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm(true, window, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("choice-cancel", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("choice-done", ui::t("Done"))
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(false, window, cx);
                            })),
                    ),
            )
    }
}

fn variants<C: Choice, T: Copy + PartialEq + 'static>(
    selected: T,
    items: &[(T, &'static str)],
    select: impl Fn(&mut C, T) + Copy + 'static,
    cx: &mut Context<Panel<C>>,
) -> Div {
    h_flex()
        .flex_wrap()
        .gap_1()
        .children(items.iter().map(|&(value, name)| {
            Button::new(name, name)
                .toggle_state(value == selected)
                .style(ButtonStyle::Outlined)
                .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                .tab_index(0_isize)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|form| select(form, value), cx);
                }))
        }))
}

// Keep the editor with its value when rows move. Reading it on Done also
// includes the last keystroke before a focus-out event has been delivered.
#[derive(Default)]
struct Text {
    initial: String,
    editor: OnceCell<Entity<Editor>>,
}

impl Text {
    fn new(initial: String) -> Self {
        Self {
            initial,
            editor: OnceCell::new(),
        }
    }

    fn read(&self, cx: &App) -> String {
        self.editor
            .get()
            .map(|editor| editor.read(cx).text(cx))
            .unwrap_or_else(|| self.initial.clone())
    }

    fn checked(&self, required: Option<&'static str>, cx: &App) -> Checked<String> {
        let text = self.read(cx);
        if let Some(message) = required
            && text.trim().is_empty()
        {
            return Err(message);
        }
        if text.contains('\0') {
            return Err(ui::t("Remove the null character."));
        }
        Ok(text)
    }

    fn input(&self, label: &str, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
        let editor = self.editor.get_or_init(|| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_text(self.initial.clone(), window, cx);
                editor
            })
        });
        let (value, runs) =
            text_field_a11y_state(("choice-field", editor.entity_id()), editor, window, cx);
        let colors = cx.theme().colors();
        h_flex()
            .id(("choice-input", editor.entity_id()))
            .debug_selector(|| format!("choice-input-{label}"))
            .role(Role::TextInput)
            .aria_label(label.to_owned())
            .aria_value(value)
            .a11y_synthetic_children(runs)
            .on_a11y_action(gpui::AccessibleAction::SetValue, {
                let editor = editor.clone();
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::Value(value)) = data {
                        editor.update(cx, |editor, cx| {
                            editor.set_text(value.to_string(), window, cx)
                        });
                    }
                }
            })
            .track_focus(&editor.focus_handle(cx).tab_index(0_isize).tab_stop(true))
            .flex_1()
            .min_w_0()
            .h_8()
            .px_2()
            .bg(colors.editor_background)
            .border_1()
            .border_color(colors.border)
            .rounded_md()
            .focus(|style| style.border_color(colors.border_focused))
            .child(editor.clone())
    }

    fn labeled(&self, label: &'static str, window: &mut Window, cx: &mut App) -> Div {
        v_flex()
            .gap_1()
            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
            .child(h_flex().w_full().child(self.input(label, window, cx)))
    }
}

#[derive(Clone, Copy)]
enum RowAction {
    Up,
    Down,
    Remove,
}

fn edit_rows<T>(rows: &mut Vec<T>, index: usize, action: RowAction) {
    if index >= rows.len() {
        return;
    }
    match action {
        RowAction::Up if index > 0 => rows.swap(index, index - 1),
        RowAction::Down if index + 1 < rows.len() => rows.swap(index, index + 1),
        RowAction::Remove => {
            rows.remove(index);
        }
        _ => {}
    }
}

fn row_actions<C: Choice>(
    title: &'static str,
    index: usize,
    count: usize,
    edit: impl Fn(&mut C, RowAction) + Copy + 'static,
    cx: &mut Context<Panel<C>>,
) -> Div {
    let buttons = [
        (
            RowAction::Up,
            IconName::ArrowUp,
            ui::t("Move Up"),
            index == 0,
        ),
        (
            RowAction::Down,
            IconName::ArrowDown,
            ui::t("Move Down"),
            index + 1 == count,
        ),
        (RowAction::Remove, IconName::Trash, ui::t("Remove"), false),
    ];
    h_flex()
        .flex_none()
        .gap_1()
        .children(buttons.into_iter().map(|(action, icon, name, disabled)| {
            IconButton::new(name, icon)
                .shape(IconButtonShape::Square)
                .icon_color(Color::Muted)
                .aria_label(format!("{name} · {title} {}", index + 1))
                .tooltip(Tooltip::text(name))
                .tab_index(0_isize)
                .disabled(disabled)
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.change(|form| edit(form, action), cx);
                }))
        }))
}

#[derive(Default)]
struct OrderedText {
    rows: Vec<Text>,
    explicit: bool,
}

impl OrderedText {
    fn new(values: Option<Vec<String>>) -> Self {
        Self {
            explicit: values.is_some(),
            rows: values
                .unwrap_or_default()
                .into_iter()
                .map(Text::new)
                .collect(),
        }
    }

    fn values(&self, cx: &App) -> Checked<Option<Vec<String>>> {
        if self.rows.is_empty() && !self.explicit {
            return Ok(None);
        }
        self.rows
            .iter()
            .map(|row| row.checked(None, cx))
            .collect::<Checked<Vec<_>>>()
            .map(Some)
    }

    fn controls<C: Choice>(
        &self,
        title: &'static str,
        add: &'static str,
        access: impl Fn(&mut C) -> Option<&mut OrderedText> + Copy + 'static,
        window: &mut Window,
        cx: &mut Context<Panel<C>>,
    ) -> Stateful<Div> {
        v_flex()
            .id("ordered-text")
            .gap_1()
            .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
            .children(self.rows.iter().enumerate().map(|(index, row)| {
                h_flex()
                    .id(("value", index))
                    .gap_1()
                    .w_full()
                    .child(row.input(&format!("{title} {}", index + 1), window, cx))
                    .child(row_actions(
                        title,
                        index,
                        self.rows.len(),
                        move |form, action| {
                            if let Some(values) = access(form) {
                                edit_rows(&mut values.rows, index, action);
                            }
                        },
                        cx,
                    ))
            }))
            .child(
                h_flex().child(
                    Button::new("add-value", add)
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .tab_index(0_isize)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.change(
                                |form| {
                                    if let Some(values) = access(form) {
                                        values.rows.push(Text::default());
                                    }
                                },
                                cx,
                            );
                            cx.on_next_frame(window, move |this, window, cx| {
                                if let Some(editor) = access(&mut this.form)
                                    .and_then(|values| values.rows.last())
                                    .and_then(|text| text.editor.get())
                                {
                                    window.focus(&editor.focus_handle(cx), cx);
                                }
                            });
                        })),
                ),
            )
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Mode {
    #[default]
    Auto,
    Disabled,
    Prettier,
    Server,
    NamedServer,
    CodeAction,
    External,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Auto => ui::t("Automatic"),
            Self::Disabled => ui::t("None"),
            Self::Prettier => "Prettier",
            Self::Server => ui::t("Language server"),
            Self::NamedServer => ui::t("Named server"),
            Self::CodeAction => ui::t("Code action"),
            Self::External => ui::t("External command"),
        }
    }

    fn of(value: &Formatter) -> Self {
        match value {
            Formatter::Auto => Self::Auto,
            Formatter::None => Self::Disabled,
            Formatter::Prettier => Self::Prettier,
            Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current) => Self::Server,
            Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific { .. }) => {
                Self::NamedServer
            }
            Formatter::CodeAction(_) => Self::CodeAction,
            Formatter::External { .. } => Self::External,
        }
    }
}

#[derive(Default)]
struct Step {
    kind: Mode,
    server: Text,
    action: Text,
    command: Text,
    arguments: OrderedText,
}

impl Step {
    fn new(value: Formatter) -> Self {
        let mut step = Self {
            kind: Mode::of(&value),
            ..Default::default()
        };
        match value {
            Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific { name }) => {
                step.server = Text::new(name);
            }
            Formatter::CodeAction(name) => step.action = Text::new(name),
            Formatter::External { command, arguments } => {
                step.command = Text::new(command);
                step.arguments = OrderedText::new(arguments);
            }
            _ => {}
        }
        step
    }

    fn value(&self, cx: &App) -> Checked<Formatter> {
        Ok(match self.kind {
            Mode::Auto => Formatter::Auto,
            Mode::Disabled => Formatter::None,
            Mode::Prettier => Formatter::Prettier,
            Mode::Server => Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current),
            Mode::NamedServer => {
                Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific {
                    name: self
                        .server
                        .checked(Some(ui::t("Enter a language server name.")), cx)?,
                })
            }
            Mode::CodeAction => Formatter::CodeAction(
                self.action
                    .checked(Some(ui::t("Enter a code action ID.")), cx)?,
            ),
            Mode::External => Formatter::External {
                command: self.command.checked(Some(ui::t("Enter a command.")), cx)?,
                // Empty and repeated arguments are meaningful to a process.
                arguments: self.arguments.values(cx)?,
            },
        })
    }
}

struct Formatters {
    steps: Vec<Step>,
    single: bool,
}

impl Choice for Formatters {
    type Value = FormatterList;

    fn summary(value: &FormatterList) -> SharedString {
        match value.as_ref() {
            [] => ui::t("None").into(),
            [only] => Mode::of(only).name().into(),
            steps => format!("{} · {}", ui::t("Formatter"), steps.len()).into(),
        }
    }

    fn new(value: FormatterList, _: Option<FormatterList>) -> Self {
        let (steps, single) = match value {
            FormatterList::Single(value) => (vec![Step::new(value)], true),
            FormatterList::Vec(values) => (values.into_iter().map(Step::new).collect(), false),
        };
        Self { steps, single }
    }

    fn value(&self, cx: &App) -> Checked<FormatterList> {
        if self.single
            && let [step] = self.steps.as_slice()
        {
            return Ok(FormatterList::Single(step.value(cx)?));
        }
        self.steps
            .iter()
            .map(|step| step.value(cx))
            .collect::<Checked<Vec<_>>>()
            .map(FormatterList::Vec)
    }

    fn header_action(cx: &mut Context<Panel<Self>>) -> Option<AnyElement> {
        Some(
            h_flex()
                .flex_none()
                .debug_selector(|| "choice-add-formatter".into())
                .child(
                    Button::new("add-formatter", ui::t("Add formatter"))
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.change(|form| form.steps.push(Step::default()), cx);
                            this.scroll.scroll_to_bottom();
                        })),
                )
                .into_any_element(),
        )
    }

    fn controls(&self, window: &mut Window, cx: &mut Context<Panel<Self>>) -> AnyElement {
        let modes = [
            Mode::Auto,
            Mode::Server,
            Mode::NamedServer,
            Mode::Prettier,
            Mode::CodeAction,
            Mode::External,
            Mode::Disabled,
        ]
        .map(|kind| (kind, kind.name()));
        // Leave the scrollbar clear of the remove buttons on the right.
        let mut body = v_flex().gap_2().pr_3().when(self.steps.is_empty(), |body| {
            body.child(
                Label::new(ui::t("No entries"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
        });
        for (index, step) in self.steps.iter().enumerate() {
            let mut row = v_flex()
                .id(("formatter-step", index))
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            Label::new(format!("{} {}", ui::t("Formatter"), index + 1))
                                .size(LabelSize::Small),
                        )
                        .child(row_actions(
                            ui::t("Formatter"),
                            index,
                            self.steps.len(),
                            move |form: &mut Self, action| {
                                edit_rows(&mut form.steps, index, action)
                            },
                            cx,
                        )),
                )
                .child(variants(
                    step.kind,
                    &modes,
                    move |form: &mut Self, kind| {
                        if let Some(step) = form.steps.get_mut(index) {
                            step.kind = kind;
                        }
                    },
                    cx,
                ));
            row = match step.kind {
                Mode::NamedServer => {
                    row.child(step.server.labeled(ui::t("Server name"), window, cx))
                }
                Mode::CodeAction => {
                    row.child(step.action.labeled(ui::t("Code action ID"), window, cx))
                }
                Mode::External => row
                    .child(step.command.labeled(ui::t("Command"), window, cx))
                    .child(step.arguments.controls(
                        ui::t("Arguments"),
                        ui::t("Add argument"),
                        move |form: &mut Self| {
                            form.steps.get_mut(index).map(|step| &mut step.arguments)
                        },
                        window,
                        cx,
                    )),
                _ => row,
            };
            body = body
                .when(index > 0, |body| body.child(Divider::horizontal()))
                .child(row);
        }
        body.into_any_element()
    }
}

struct Environment {
    enabled: bool,
    manager: Option<CondaManager>,
    initial: VenvSettings,
    local: Option<VenvSettings>,
}

impl Choice for Environment {
    type Value = VenvSettings;

    fn editable(value: &VenvSettings, explicit: bool) -> VenvSettings {
        match value {
            VenvSettings::On { conda_manager, .. } if !explicit => VenvSettings::On {
                activate_script: None,
                venv_name: None,
                directories: None,
                conda_manager: *conda_manager,
            },
            _ => value.clone(),
        }
    }

    fn summary(value: &VenvSettings) -> SharedString {
        match value {
            VenvSettings::Off => ui::t("Off"),
            VenvSettings::On { .. } => ui::t("On"),
        }
        .into()
    }

    fn new(value: VenvSettings, saved: Option<VenvSettings>) -> Self {
        // The terminal consumes only the on/off state and the Conda manager.
        // A pending Off may still be undone before the settings window applies it.
        let local = saved.filter(|setting| matches!(setting, VenvSettings::On { .. }));
        let manager = match (&value, &local) {
            (VenvSettings::On { conda_manager, .. }, _)
            | (VenvSettings::Off, Some(VenvSettings::On { conda_manager, .. })) => *conda_manager,
            _ => None,
        };
        Self {
            enabled: matches!(value, VenvSettings::On { .. }),
            manager,
            initial: value,
            local,
        }
    }

    fn value(&self, _: &App) -> Checked<VenvSettings> {
        if !self.enabled {
            return Ok(VenvSettings::Off);
        }
        if self
            .initial
            .as_option()
            .is_some_and(|current| current.conda_manager == self.manager.unwrap_or_default())
        {
            return Ok(self.initial.clone());
        }

        // Preserve other properties of an explicit override, but do not copy a
        // parent scope's paths or script into a new override.
        let mut value = self.local.clone().unwrap_or(VenvSettings::On {
            activate_script: None,
            venv_name: None,
            directories: None,
            conda_manager: None,
        });
        if let VenvSettings::On { conda_manager, .. } = &mut value {
            *conda_manager = self.manager;
        }
        Ok(value)
    }

    fn controls(&self, _: &mut Window, cx: &mut Context<Panel<Self>>) -> AnyElement {
        let body = v_flex().gap_2().child(variants(
            self.enabled,
            &[(false, ui::t("Off")), (true, ui::t("On"))],
            |form: &mut Self, enabled| form.enabled = enabled,
            cx,
        ));
        if !self.enabled {
            let warn = self.local.is_some() && matches!(self.initial, VenvSettings::On { .. });
            return body
                .when(warn, |body| {
                    let message =
                        ui::t("Turning this off removes the configured environment options.");
                    body.child(
                        div()
                            .id("environment-warning")
                            .role(Role::Alert)
                            .aria_label(message)
                            .child(
                                Label::new(message)
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            ),
                    )
                })
                .into_any_element();
        }
        body.child(
            Label::new(ui::t("Conda manager"))
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(variants(
            self.manager.unwrap_or_default(),
            &[
                (CondaManager::Auto, ui::t("Automatic")),
                (CondaManager::Conda, "Conda"),
                (CondaManager::Mamba, "Mamba"),
                (CondaManager::Micromamba, "Micromamba"),
            ],
            |form: &mut Self, manager| {
                if form.manager.unwrap_or_default() != manager {
                    form.manager = Some(manager);
                }
            },
            cx,
        ))
        .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum HeightMode {
    Standard,
    Comfortable,
    Custom,
}

struct LineHeight {
    mode: HeightMode,
    custom: Text,
}

fn parse_height(text: &str) -> Checked<TerminalLineHeight> {
    // The terminal clamps values below 1 and the settings serializer rounds to
    // hundredths. Never accept an edit that would silently change on reload.
    if let Ok(height) = text.trim().parse::<f32>()
        && height.is_finite()
        && height >= 1.
        && (height * 100.).round() / 100. == height
    {
        Ok(TerminalLineHeight::Custom(height))
    } else {
        Err(ui::t(
            "Use a line height of at least 1 with up to two decimal places.",
        ))
    }
}

impl Choice for LineHeight {
    type Value = TerminalLineHeight;

    fn summary(value: &TerminalLineHeight) -> SharedString {
        match value {
            TerminalLineHeight::Comfortable => ui::t("Comfortable").into(),
            TerminalLineHeight::Standard => ui::t("Standard").into(),
            TerminalLineHeight::Custom(height) => format!("{} · {height}", ui::t("Custom")).into(),
        }
    }

    fn new(value: TerminalLineHeight, _: Option<TerminalLineHeight>) -> Self {
        let (mode, custom) = match value {
            TerminalLineHeight::Comfortable => {
                (HeightMode::Comfortable, format!("{:.2}", value.value()))
            }
            TerminalLineHeight::Standard => (HeightMode::Standard, value.value().to_string()),
            TerminalLineHeight::Custom(height) => (HeightMode::Custom, height.to_string()),
        };
        Self {
            mode,
            custom: Text::new(custom),
        }
    }

    fn value(&self, cx: &App) -> Checked<TerminalLineHeight> {
        match self.mode {
            HeightMode::Comfortable => Ok(TerminalLineHeight::Comfortable),
            HeightMode::Standard => Ok(TerminalLineHeight::Standard),
            HeightMode::Custom => parse_height(&self.custom.read(cx)),
        }
    }

    fn controls(&self, window: &mut Window, cx: &mut Context<Panel<Self>>) -> AnyElement {
        v_flex()
            .gap_2()
            .child(variants(
                self.mode,
                &[
                    (HeightMode::Standard, ui::t("Standard")),
                    (HeightMode::Comfortable, ui::t("Comfortable")),
                    (HeightMode::Custom, ui::t("Custom")),
                ],
                |form: &mut Self, mode| form.mode = mode,
                cx,
            ))
            .when(self.mode == HeightMode::Custom, |body| {
                body.child(self.custom.labeled(ui::t("Line Height"), window, cx))
            })
            .into_any_element()
    }
}

type Modifier = fn(&mut ModifiersContent) -> &mut bool;

const MODIFIERS: [(&str, Modifier); 5] = [
    ("Ctrl", |keys| &mut keys.control),
    (
        if cfg!(target_os = "macos") {
            "Option"
        } else {
            "Alt"
        },
        |keys| &mut keys.alt,
    ),
    ("Shift", |keys| &mut keys.shift),
    (
        if cfg!(target_os = "macos") {
            "Cmd"
        } else if cfg!(windows) {
            "Win"
        } else {
            "Super"
        },
        |keys| &mut keys.platform,
    ),
    ("Fn", |keys| &mut keys.function),
];

impl Choice for ModifiersContent {
    type Value = Self;

    fn summary(value: &Self) -> SharedString {
        let mut keys = value.clone();
        let active = MODIFIERS
            .into_iter()
            .filter_map(|(name, key)| (*key(&mut keys)).then_some(name))
            .collect::<Vec<_>>();
        if active.is_empty() {
            ui::t("None").into()
        } else {
            active.join("+").into()
        }
    }

    fn new(value: Self, _: Option<Self>) -> Self {
        value
    }

    fn value(&self, _: &App) -> Checked<Self> {
        Ok(self.clone())
    }

    fn controls(&self, _: &mut Window, cx: &mut Context<Panel<Self>>) -> AnyElement {
        let mut keys = self.clone();
        v_flex()
            .gap_2()
            .children(MODIFIERS.into_iter().map(|(name, key)| {
                h_flex().justify_between().child(Label::new(name)).child(
                    Switch::new(name, (*key(&mut keys)).into())
                        .aria_label(name)
                        .tab_index(0_isize)
                        .on_click(cx.listener(move |this, state, _, cx| {
                            this.change(
                                |keys| *key(keys) = *state == ui::ToggleState::Selected,
                                cx,
                            );
                        })),
                )
            }))
            .into_any_element()
    }
}
