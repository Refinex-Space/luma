use super::*;
use collections::HashMap as SettingsMap;
use gpui::{DismissEvent, EventEmitter};
use serde_json::Value;
use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::BuildHasher,
};
use util::paths::PathMatcher;

#[cfg(test)]
mod tests;

pub(super) fn register(renderer: &mut SettingFieldRenderer) {
    renderer
        .add_basic_renderer::<SettingsMap<String, String>>(render_map)
        .add_basic_renderer::<SettingsMap<String, bool>>(render_map)
        .add_basic_renderer::<SettingsMap<String, Arc<str>>>(render_map)
        .add_basic_renderer::<SettingsMap<String, Value>>(render_map)
        .add_basic_renderer::<BTreeMap<String, bool>>(render_map)
        .add_basic_renderer::<BTreeMap<String, settings::CodeQualityRule>>(render_map)
        .add_basic_renderer::<settings::FontFeaturesContent>(render_map)
        .add_basic_renderer::<settings::FileTypeMap>(render_map);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Variable,
    Action,
    Feature,
    Digraph,
    Patterns,
    Option,
    Language,
    Rule,
}

type Rows = Vec<(String, Value)>;
type Validation<T> = std::result::Result<T, &'static str>;

fn validate_key(
    kind: Kind,
    key: &str,
    previous: Option<&str>,
    rows: &[(String, Value)],
) -> Validation<()> {
    if key.trim().is_empty() || key.chars().any(char::is_control) {
        return Err(ui::t("Enter a name"));
    }
    match kind {
        Kind::Variable if key.contains('=') || key != key.trim() => {
            return Err(ui::t("Enter a valid variable name"));
        }
        Kind::Option if matches!(key, "allowed" | "parser" | "plugins") => {
            return Err(ui::t("Use the matching Prettier setting for this option."));
        }
        Kind::Feature
            if key.len() != 4 || !key.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
        {
            return Err(ui::t("Use four ASCII letters or digits"));
        }
        Kind::Digraph if key.chars().count() != 2 => {
            return Err(ui::t("Use exactly two characters"));
        }
        Kind::Language
            if key.contains(['.', '/', '\\'])
                || key
                    .chars()
                    .any(|ch| ch.is_uppercase() || ch.is_whitespace()) =>
        {
            return Err(ui::t("Use a lowercase file extension without a dot"));
        }
        Kind::Rule
            if key.chars().any(char::is_whitespace)
                || key.split_once(':').is_none_or(|(repository, rule)| {
                    repository.is_empty() || rule.is_empty() || rule.contains(':')
                }) =>
        {
            return Err(ui::t("Use a rule key such as python:S139"));
        }
        _ => {}
    }
    if previous != Some(key) && rows.iter().any(|(existing, _)| existing == key) {
        return Err(ui::t("A key with that name already exists"));
    }
    Ok(())
}

fn number(kind: Kind, input: &str) -> Validation<Value> {
    if kind == Kind::Feature {
        input
            .trim()
            .parse::<u32>()
            .map(Value::from)
            .map_err(|_| ui::t("Enter a whole number from 0 to 4294967295"))
    } else {
        input
            .trim()
            .parse::<serde_json::Number>()
            .map(Value::Number)
            .map_err(|_| ui::t("Enter a valid number"))
    }
}

fn pattern_values(patterns: Vec<String>) -> Validation<Value> {
    let mut unique = HashSet::new();
    if patterns.is_empty()
        || patterns
            .iter()
            .any(|pattern| pattern.trim().is_empty() || pattern.chars().any(char::is_control))
        || PathMatcher::new(&patterns, PathStyle::local()).is_err()
    {
        return Err(ui::t("Enter a valid file pattern"));
    }
    if patterns.iter().any(|pattern| !unique.insert(pattern)) {
        return Err(ui::t("Each pattern must be unique"));
    }
    Ok(Value::Array(
        patterns.into_iter().map(Value::String).collect(),
    ))
}

#[derive(PartialEq)]
enum Revision {
    Plain(Value),
    Masked(u64),
}

trait MapField: Default + Clone + Send + 'static {
    const KIND: Kind;
    type Item: serde::de::DeserializeOwned;
    fn entries(&self) -> impl Iterator<Item = (&str, &Self::Item)>;
    fn preview(item: &Self::Item) -> Value;
    fn revision(item: &Self::Item, _: &RandomState) -> Revision {
        Revision::Plain(Self::preview(item))
    }
    fn rows(&self) -> Rows {
        self.entries()
            .map(|(key, value)| (key.to_owned(), Self::preview(value)))
            .collect()
    }
    fn remove(&mut self, key: &str) -> Option<Self::Item>;
    fn insert(&mut self, key: String, value: Self::Item);
}

macro_rules! map_field {
    ($map:ident, $item:ty, $kind:ident, $preview:expr $(, $revision:item)?) => {
        impl MapField for $map<String, $item> {
            const KIND: Kind = Kind::$kind;
            type Item = $item;
            fn entries(&self) -> impl Iterator<Item = (&str, &Self::Item)> {
                self.iter().map(|(key, value)| (key.as_str(), value))
            }
            fn preview(item: &Self::Item) -> Value { ($preview)(item) }
            $($revision)?
            fn remove(&mut self, key: &str) -> Option<Self::Item> {
                $map::remove(self, key)
            }
            fn insert(&mut self, key: String, value: Self::Item) {
                $map::insert(self, key, value);
            }
        }
    };
}

// The per-popover comparison token stays outside the rows, input and accessibility data.
map_field!(
    SettingsMap,
    String,
    Variable,
    |_: &String| Value::Null,
    fn revision(item: &Self::Item, random: &RandomState) -> Revision {
        Revision::Masked(random.hash_one(item))
    }
);
map_field!(SettingsMap, bool, Action, |value: &bool| Value::Bool(
    *value
));
map_field!(SettingsMap, Arc<str>, Digraph, |value: &Arc<str>| {
    Value::String(value.to_string())
});
map_field!(SettingsMap, Value, Option, Value::clone);
map_field!(BTreeMap, bool, Language, |value: &bool| Value::Bool(*value));
map_field!(
    BTreeMap,
    settings::CodeQualityRule,
    Rule,
    |rule: &settings::CodeQualityRule| serde_json::json!(rule)
);

fn rule_value(
    enabled: Option<bool>,
    parameters: impl IntoIterator<Item = (String, String)>,
) -> Validation<Value> {
    let mut values = BTreeMap::new();
    for (name, value) in parameters {
        if name.trim().is_empty() || name.trim() != name || name.chars().any(char::is_control) {
            return Err(ui::t("Enter a name"));
        }
        if values.insert(name, value).is_some() {
            return Err(ui::t("A key with that name already exists"));
        }
    }
    let rule = settings::CodeQualityRule {
        enabled,
        parameters: (!values.is_empty()).then_some(values),
    };
    Ok(serde_json::json!(rule))
}

fn rule_state(enabled: Option<bool>) -> &'static str {
    match enabled {
        None => ui::t("Inherit"),
        Some(true) => ui::t("Enabled"),
        Some(false) => ui::t("Disabled"),
    }
}

impl MapField for settings::FontFeaturesContent {
    const KIND: Kind = Kind::Feature;
    type Item = u32;
    fn entries(&self) -> impl Iterator<Item = (&str, &Self::Item)> {
        self.0.iter().map(|(key, value)| (key.as_str(), value))
    }
    fn preview(item: &u32) -> Value {
        Value::from(*item)
    }
    fn remove(&mut self, key: &str) -> Option<u32> {
        self.0.shift_remove(key)
    }
    fn insert(&mut self, key: String, value: u32) {
        self.0.insert(key, value);
    }
}

impl MapField for settings::FileTypeMap {
    const KIND: Kind = Kind::Patterns;
    type Item = settings::ExtendingSet<String>;
    fn entries(&self) -> impl Iterator<Item = (&str, &Self::Item)> {
        self.0.iter().map(|(key, value)| (key.as_ref(), value))
    }
    fn preview(item: &Self::Item) -> Value {
        Value::Array(item.0.iter().cloned().map(Value::String).collect())
    }
    fn remove(&mut self, key: &str) -> Option<Self::Item> {
        self.0.remove(key)
    }
    fn insert(&mut self, key: String, value: Self::Item) {
        self.0.insert(key.into(), value);
    }
}

enum Edit {
    Remove(String),
    Put {
        previous: Option<String>,
        key: String,
        value: Option<Value>,
    },
}

impl Edit {
    fn put(previous: Option<&str>, key: &str, value: Option<Value>) -> Self {
        Self::Put {
            previous: previous.map(str::to_owned),
            key: key.to_owned(),
            value,
        }
    }

    fn apply<T: MapField>(self, target: &mut T) -> Validation<()> {
        let stale = ui::t("Settings changed. Reopen this list.");
        match self {
            Self::Remove(key) => {
                target.remove(&key).ok_or(stale)?;
            }
            Self::Put {
                previous,
                key,
                value,
            } => {
                let rows = target.rows();
                validate_key(T::KIND, &key, previous.as_deref(), &rows)?;
                if previous
                    .as_ref()
                    .is_some_and(|old| !rows.iter().any(|(name, _)| name == old))
                {
                    return Err(stale);
                }
                let replacement = value
                    .map(serde_json::from_value::<T::Item>)
                    .transpose()
                    .map_err(|_| ui::t("Enter a value"))?;
                if previous.as_ref() == Some(&key) {
                    if let Some(value) = replacement {
                        target.insert(key, value);
                    }
                } else {
                    let previous = previous.and_then(|old| target.remove(&old));
                    target.insert(key, replacement.or(previous).ok_or(stale)?);
                }
            }
        }
        Ok(())
    }
}

fn local_rows<T: MapField>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: &SettingsUiFile,
    language: Option<SharedString>,
    cx: &App,
) -> Rows {
    let mut rows = with_language(language, || {
        changes
            .content(file, cx)
            .and_then(|content| field.explicit_value(content))
            .map(MapField::rows)
            .unwrap_or_default()
    });
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    rows
}

type WriteEntry = Rc<dyn Fn(Edit, &mut Window, &mut App) -> Validation<()>>;
type Versions = HashMap<String, Rc<Revision>>;

fn versions<T: MapField>(map: Option<&T>, random: &RandomState) -> Versions {
    map.into_iter()
        .flat_map(MapField::entries)
        .map(|(key, item)| (key.to_owned(), Rc::new(T::revision(item, random))))
        .collect()
}

fn unchanged<T: MapField>(
    map: Option<&T>,
    original: &Versions,
    key: &str,
    random: &RandomState,
) -> bool {
    let current = map
        .and_then(|map| map.entries().find(|(name, _)| *name == key))
        .map(|(_, item)| T::revision(item, random));
    current.as_ref() == original.get(key).map(Rc::as_ref)
}

fn writer<T: MapField>(
    field: SettingField<T>,
    file: SettingsUiFile,
    language: Option<SharedString>,
    origin: &Entity<SettingsWindow>,
    cx: &App,
) -> WriteEntry {
    let random = RandomState::new();
    let (visible, stored) = with_language(language.clone(), || {
        let changes = &origin.read(cx).changes;
        let visible = versions(
            changes
                .content(&file, cx)
                .and_then(|content| field.explicit_value(content)),
            &random,
        );
        // A pending draft may mask the external replacement of just one key.
        let stored = if changes.modified(&file) {
            versions(
                file.persisted(cx)
                    .and_then(|content| field.explicit_value(content)),
                &random,
            )
        } else {
            visible.clone()
        };
        (RefCell::new(visible), stored)
    });
    let origin = origin.downgrade();
    Rc::new(move |edit, window, cx| {
        let stale = ui::t("Settings changed. Reopen this list.");
        let owner = window
            .root::<SettingsWindow>()
            .flatten()
            .filter(|owner| owner.downgrade() == origin)
            .ok_or(stale)?;
        owner.update(cx, |settings, cx| {
            if settings.current_file != file || settings.current_language() != language || settings.changes.saving || file.is_server() {
                return Err(stale);
            }
            with_language(language.clone(), || {
                let current = settings.changes.content(&file, cx).and_then(|content| field.explicit_value(content));
                let persisted = file.persisted(cx).and_then(|content| field.explicit_value(content));
                let matches = |key: &str| unchanged(current, &visible.borrow(), key, &random)
                    && unchanged(persisted, &stored, key, &random);
                let removed = match &edit {
                    Edit::Remove(key) if matches(key) => Some(key.clone()),
                    Edit::Put { previous, key, .. } if matches(key)
                        && previous.as_deref().is_none_or(|old| old == key || matches(old)) => None,
                    _ => return Err(stale),
                };
                let mut target = current.cloned().unwrap_or_default();
                edit.apply(&mut target)?;
                let has_entries = target.entries().next().is_some();
                let value = has_entries.then_some(target);
                telemetry::event!("Settings Change", setting = field.json_path, type = file.setting_type());
                settings.stage(file.clone(), |content, app| (field.write)(content, value, app), cx);
                // Removing a row leaves this popover open. Other keys retain their opening versions.
                if let Some(removed) = removed {
                    visible.borrow_mut().remove(&removed);
                }
                Ok(())
            })
        })
    })
}

fn render_map<T: MapField>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let language = capture_language();
    let count = changes
        .content(&file, cx)
        .and_then(|content| field.explicit_value(content))
        .map_or(0, |map| map.entries().count());
    let label = if count == 0 {
        ui::t("Add").to_owned()
    } else {
        format!("{} ({})", ui::t("Edit"), count)
    };
    let path = field.json_path.unwrap_or(title);
    let handle = ui::PopoverMenuHandle::default();
    let id = format!(
        "map-field-{path}-{}",
        language.as_deref().unwrap_or_default()
    );
    let menu = PopoverMenu::new(id)
        .trigger(wire_picker_trigger_a11y(
            Button::new(path, label)
                .style(ButtonStyle::Outlined)
                .size(ButtonSize::Medium)
                .truncate(true)
                .end_icon(
                    Icon::new(if count == 0 {
                        IconName::Plus
                    } else {
                        IconName::Pencil
                    })
                    .size(IconSize::Small)
                    .color(Color::Muted),
                )
                .tab_index(0_isize)
                .aria_label(title)
                .aria_description(description)
                .disabled(changes.saving),
            handle.clone(),
        ))
        .menu(move |window, cx| {
            let owner = window.root::<SettingsWindow>().flatten()?;
            let settings = owner.read(cx);
            if settings.current_file != file
                || settings.current_language() != language
                || settings.changes.saving
                || file.is_server()
            {
                return None;
            }
            let rows = local_rows(&settings.changes, field, &file, language.clone(), cx);
            let write = writer(field, file.clone(), language.clone(), &owner, cx);
            Some(cx.new(|cx| MapEditor::new(title, T::KIND, rows, write, window, cx)))
        })
        .with_handle(handle)
        .anchor(gpui::Anchor::TopRight)
        .offset(point(px(0.), px(2.)));
    div()
        .debug_selector(move || format!("settings-map-{path}"))
        .max_w(rems(9.5))
        .flex_none()
        .child(menu)
        .into_any_element()
}

// A masked Editor still copies selections to the primary clipboard on Linux.
// This replacement-only control never receives the previous value and provides
// no text export, even to platform text services.
struct VariableInput {
    focus: FocusHandle,
    value: String,
    selection: Range<usize>,
    marked: Option<Range<usize>>,
}

impl VariableInput {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            value: String::new(),
            selection: 0..0,
            marked: None,
        }
    }

    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        input: &str,
        marked: bool,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.clone());
        let mut text = self.value.encode_utf16().collect::<Vec<_>>();
        if text.get(range.clone()).is_none() {
            return;
        }
        let end = range.start + input.encode_utf16().count();
        text.splice(range.clone(), input.encode_utf16());
        let Ok(text) = String::from_utf16(&text) else {
            return;
        };
        self.value = text;
        self.selection = end..end;
        self.marked = marked.then_some(range.start..end);
        cx.notify();
    }

    fn backspace(&mut self, cx: &mut Context<Self>) {
        if self.selection.is_empty() && self.marked.is_none() {
            if let Some(last) = self.value.pop() {
                let end = self.selection.end.saturating_sub(last.len_utf16());
                self.selection = end..end;
                cx.notify();
            }
        } else {
            self.replace(None, "", false, cx);
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selection = 0..self.value.encode_utf16().count();
        self.marked = None;
        cx.notify();
    }

    fn paste_value(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace(None, &text, false, cx);
        }
    }
}

impl gpui::EntityInputHandler for VariableInput {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gpui::UTF16Selection> {
        Some(gpui::UTF16Selection {
            range: self.selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone()
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, false, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, true, cx);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: gpui::Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gpui::Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Focusable for VariableInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for VariableInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.clone();
        let entity = cx.entity();
        let colors = cx.theme().colors();
        h_flex()
            .id("map-variable-input")
            .debug_selector(|| "map-variable-input".into())
            .role(Role::PasswordInput)
            .aria_label(ui::t("Value"))
            .track_focus(&focus)
            .relative()
            .w_full()
            .min_w_0()
            .h_8()
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.editor_background)
            .focus(|field| field.border_color(colors.border_focused))
            .cursor_text()
            .on_click(cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)))
            .on_action(|_: &editor::actions::Copy, _, cx| cx.stop_propagation())
            .on_action(|_: &editor::actions::Cut, _, cx| cx.stop_propagation())
            .on_action(cx.listener(|this, _: &editor::actions::Paste, _, cx| this.paste_value(cx)))
            .on_action(
                cx.listener(|this, _: &editor::actions::SelectAll, _, cx| this.select_all(cx)),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                let shortcut = key.modifiers.platform || key.modifiers.control;
                match key.key.as_str() {
                    "backspace" => this.backspace(cx),
                    "delete" if !this.selection.is_empty() => this.backspace(cx),
                    "a" if shortcut => this.select_all(cx),
                    "v" if shortcut => this.paste_value(cx),
                    "x" | "c" if shortcut => {}
                    _ => return,
                }
                window.prevent_default();
                cx.stop_propagation();
            }))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .when(!self.selection.is_empty(), |field| {
                        field.bg(colors.element_selected)
                    })
                    .child(Label::new("•".repeat(self.value.chars().take(24).count()))),
            )
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus,
                            gpui::ElementInputHandler::new(bounds, entity),
                            cx,
                        );
                    },
                )
                .absolute()
                .inset_0(),
            )
    }
}

fn input(initial: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        if !initial.is_empty() {
            editor.set_text(initial, window, cx);
        }
        editor
    })
}

fn input_field(
    id: impl Into<ElementId>,
    label: &'static str,
    editor: &Entity<Editor>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let id = id.into();
    let (value, runs) = text_field_a11y_state(id.clone(), editor, window, cx);
    let focus = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .role(Role::TextInput)
        .aria_label(label)
        .aria_value(value)
        .a11y_synthetic_children(runs)
        .track_focus(&focus)
        .flex_1()
        .w_full()
        .min_w_0()
        .h_8()
        .px_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .focus(|style| style.border_color(colors.border_focused))
        .child(editor.clone())
        .into_any_element()
}

enum Control {
    Text(Entity<Editor>),
    Number(Entity<Editor>),
    Boolean(bool),
    Null,
    Nested,
    Variable(Option<Entity<VariableInput>>),
    Patterns(Vec<Entity<Editor>>),
    Rule {
        enabled: Option<bool>,
        parameters: Vec<(Entity<Editor>, Entity<Editor>)>,
    },
}

impl Control {
    fn new(kind: Kind, initial: Option<&Value>, window: &mut Window, cx: &mut App) -> Self {
        match kind {
            Kind::Variable => Self::Variable(initial.is_none().then(|| cx.new(VariableInput::new))),
            Kind::Patterns => {
                let mut fields = initial
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|pattern| input(pattern, window, cx))
                    .collect::<Vec<_>>();
                if fields.is_empty() {
                    fields.push(input("", window, cx));
                }
                Self::Patterns(fields)
            }
            Kind::Action | Kind::Language => {
                Self::Boolean(initial.and_then(Value::as_bool).unwrap_or(true))
            }
            Kind::Rule => {
                let enabled = initial.map_or(Some(true), |rule| {
                    rule.get("enabled").and_then(Value::as_bool)
                });
                let parameters = initial
                    .and_then(|value| value.get("parameters"))
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, value)| {
                        Some((input(name, window, cx), input(value.as_str()?, window, cx)))
                    })
                    .collect();
                Self::Rule {
                    enabled,
                    parameters,
                }
            }
            Kind::Feature => Self::Number(input(
                &initial.map_or_else(|| "1".into(), Value::to_string),
                window,
                cx,
            )),
            Kind::Digraph | Kind::Option => match initial {
                Some(Value::Number(number)) => Self::Number(input(&number.to_string(), window, cx)),
                Some(Value::Bool(enabled)) => Self::Boolean(*enabled),
                Some(Value::Null) => Self::Null,
                Some(Value::Object(_) | Value::Array(_)) => Self::Nested,
                _ => Self::Text(input(
                    initial.and_then(Value::as_str).unwrap_or_default(),
                    window,
                    cx,
                )),
            },
        }
    }

    fn value(&self, kind: Kind, cx: &App) -> Validation<Option<Value>> {
        Ok(match self {
            Self::Text(field) => {
                let text = field.read(cx).text(cx);
                if kind == Kind::Digraph && text.is_empty() {
                    return Err(ui::t("Enter a value"));
                }
                Some(Value::String(text))
            }
            Self::Number(field) => Some(number(kind, &field.read(cx).text(cx))?),
            Self::Boolean(enabled) => Some(Value::Bool(*enabled)),
            Self::Rule {
                enabled,
                parameters,
            } => Some(rule_value(
                *enabled,
                parameters
                    .iter()
                    .map(|(name, value)| (name.read(cx).text(cx), value.read(cx).text(cx))),
            )?),
            Self::Null => Some(Value::Null),
            Self::Nested | Self::Variable(None) => None,
            Self::Variable(Some(input)) => {
                let input = input.read(cx);
                if input.marked.is_some() || input.value.contains('\0') {
                    return Err(ui::t("Enter a value"));
                }
                Some(Value::String(input.value.clone()))
            }
            Self::Patterns(fields) => Some(pattern_values(
                fields.iter().map(|input| input.read(cx).text(cx)).collect(),
            )?),
        })
    }
}

struct Form {
    previous: Option<String>,
    key: Entity<Editor>,
    value: Control,
}

struct MapEditor {
    focus: FocusHandle,
    title: &'static str,
    kind: Kind,
    rows: Rows,
    selected: usize,
    form: Option<Form>,
    error: Option<&'static str>,
    scroll: ScrollHandle,
    write: WriteEntry,
}

impl EventEmitter<DismissEvent> for MapEditor {}

impl Focusable for MapEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.form
            .as_ref()
            .map(|form| form.key.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }
}

impl MapEditor {
    fn new(
        title: &'static str,
        kind: Kind,
        rows: Rows,
        write: WriteEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = rows.is_empty().then(|| Form {
            previous: None,
            key: input("", window, cx),
            value: Control::new(kind, None, window, cx),
        });
        Self {
            focus: cx.focus_handle(),
            title,
            kind,
            rows,
            selected: 0,
            form,
            error: None,
            scroll: ScrollHandle::new(),
            write,
        }
    }

    fn open(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let entry = match index {
            Some(index) => {
                let Some(row) = self.rows.get(index) else {
                    return;
                };
                self.selected = index;
                Some(row)
            }
            None => None,
        };
        let key = input(entry.map_or("", |(name, _)| name), window, cx);
        let value = Control::new(self.kind, entry.map(|(_, value)| value), window, cx);
        self.form = Some(Form {
            previous: entry.map(|(key, _)| key.clone()),
            key: key.clone(),
            value,
        });
        self.error = None;
        self.scroll = ScrollHandle::new();
        window.focus(&key.focus_handle(cx), cx);
        cx.notify();
    }

    fn select(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) {
        if self.form.is_some() || !self.focus.is_focused(window) {
            cx.propagate();
            return;
        }
        self.selected = index.min(self.rows.len().saturating_sub(1));
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn remove(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, _)) = self.rows.get(index) else {
            return;
        };
        if let Err(message) = (self.write)(Edit::Remove(key.clone()), window, cx) {
            self.error = Some(message);
        } else {
            self.rows.remove(index);
            self.selected = index.min(self.rows.len().saturating_sub(1));
            self.error = None;
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn dismiss(&self, window: &mut Window, cx: &mut Context<Self>) {
        // PopoverMenu checks the opening focus handle before restoring the previous one.
        if self.focus.contains_focused(window, cx) {
            window.focus(&self.focus_handle(cx), cx);
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.is_some() && !self.rows.is_empty() {
            self.form = None;
            self.error = None;
            self.scroll = ScrollHandle::new();
            self.scroll.scroll_to_item(self.selected);
            window.focus(&self.focus, cx);
            cx.notify();
        } else {
            self.dismiss(window, cx);
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(form) = &self.form else {
            self.dismiss(window, cx);
            return true;
        };
        let key = form.key.read(cx).text(cx);
        let previous = form.previous.as_deref();
        let result = validate_key(self.kind, &key, previous, &self.rows).and_then(|()| {
            let edit = match &form.value {
                // Inherit without parameters has no local override to save.
                Control::Rule {
                    enabled: None,
                    parameters,
                } if parameters.is_empty() => {
                    if previous != Some(key.as_str()) {
                        return Err(ui::t("Enable or disable this rule, or add a parameter."));
                    }
                    Edit::Remove(key)
                }
                control => Edit::put(previous, &key, control.value(self.kind, cx)?),
            };
            (self.write)(edit, window, cx)
        });
        if let Err(message) = result {
            self.error = Some(message);
            cx.notify();
            false
        } else {
            self.dismiss(window, cx);
            true
        }
    }

    fn preview(&self, value: &Value) -> String {
        if self.kind == Kind::Variable {
            return "••••••".into();
        }
        if self.kind == Kind::Rule {
            return rule_state(value.get("enabled").and_then(Value::as_bool)).to_owned();
        }
        match value {
            Value::Bool(active) => if *active { ui::t("On") } else { ui::t("Off") }.into(),
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Null => ui::t("Null").into(),
            Value::Array(entries) if self.kind == Kind::Patterns => entries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" · "),
            Value::Array(entries) => format!("{} ({})", ui::t("List"), entries.len()),
            Value::Object(entries) => format!("{} ({})", ui::t("Object"), entries.len()),
        }
    }

    fn list(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let rows = v_flex()
            .id("map-rows")
            .role(Role::ListBox)
            .aria_label(self.title)
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.rows.is_empty(), |rows| {
                rows.child(Label::new(ui::t("No entries")).color(Color::Muted))
            })
            .children(self.rows.iter().enumerate().map(|(index, (key, value))| {
                let selected = index == self.selected;
                let preview = self.preview(value);
                ui::ListItem::new(("map-row", index))
                    .inset(true)
                    .aria_role(Role::ListBoxOption)
                    .aria_label(key.clone())
                    .when(self.kind != Kind::Variable, |row| {
                        row.aria_description(preview.clone())
                    })
                    .toggle_state(selected)
                    .when(selected, |row| row.aria_active_descendant())
                    .focused(selected && self.focus.is_focused(window))
                    .spacing(ui::ListItemSpacing::Sparse)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Label::new(key.clone()).truncate()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Label::new(preview).color(Color::Muted).truncate()),
                            ),
                    )
                    .end_slot(
                        h_flex()
                            .gap_1()
                            .child(
                                IconButton::new(("map-edit", index), IconName::Pencil)
                                    .tab_index(0_isize)
                                    .aria_label(format!("{} {key}", ui::t("Edit")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open(Some(index), window, cx);
                                    })),
                            )
                            .child(
                                IconButton::new(("map-remove", index), IconName::Trash)
                                    .tab_index(0_isize)
                                    .aria_label(format!("{} {key}", ui::t("Remove")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.remove(index, window, cx);
                                    })),
                            ),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.open(Some(index), window, cx)),
                    )
            }));
        rows.vertical_scrollbar_for(&self.scroll, window, cx)
            .into_any_element()
    }

    fn choices<const N: usize>(
        &self,
        labels: [&'static str; N],
        selected: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let buttons = labels.into_iter().enumerate().map(|(index, label)| {
            let button = Button::new(("map-choice", index), label)
                .tab_index(0_isize)
                .toggle_state(index == selected)
                .when(index == selected, |button| {
                    button.style(ButtonStyle::Tinted(ui::TintColor::Accent))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    let Some(form) = &mut this.form else { return };
                    if index == selected {
                        return;
                    }
                    if let Control::Rule { enabled, .. } = &mut form.value {
                        *enabled = match index {
                            1 => Some(true),
                            2 => Some(false),
                            _ => None,
                        };
                    } else {
                        form.value = match index {
                            0 => Control::Text(input("", window, cx)),
                            1 => Control::Number(input("", window, cx)),
                            2 => Control::Boolean(true),
                            _ => Control::Null,
                        };
                    }
                    this.error = None;
                    cx.notify();
                }));
            div()
                .debug_selector(move || format!("settings-map-choice-{index}"))
                .child(button)
        });
        h_flex()
            .w_full()
            .flex_wrap()
            .gap_1()
            .children(buttons)
            .into_any_element()
    }

    fn add_button(&self, label: &'static str, cx: &Context<Self>) -> AnyElement {
        h_flex()
            .debug_selector(|| "settings-map-add-detail".into())
            .child(
                Button::new("add-map-detail", label)
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .tab_index(0_isize)
                    .on_click(cx.listener(|this, _, window, cx| this.add_detail(window, cx))),
            )
            .into_any_element()
    }

    fn add_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        let first = input("", window, cx);
        match &mut form.value {
            Control::Rule { parameters, .. } => {
                let value = input("", window, cx);
                first.update(cx, |input, cx| {
                    input.set_placeholder_text(ui::t("Parameter"), window, cx)
                });
                value.update(cx, |input, cx| {
                    input.set_placeholder_text(ui::t("Value"), window, cx)
                });
                parameters.push((first.clone(), value));
            }
            Control::Patterns(patterns) => patterns.push(first.clone()),
            _ => return,
        }
        window.focus(&first.focus_handle(cx), cx);
        self.scroll.scroll_to_bottom();
        self.error = None;
        cx.notify();
    }

    fn remove_detail(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        let next = match &mut form.value {
            Control::Rule { parameters, .. } if index < parameters.len() => {
                parameters.remove(index);
                parameters
                    .get(index)
                    .or_else(|| parameters.last())
                    .map(|(name, _)| name)
            }
            Control::Patterns(patterns) if index < patterns.len() && patterns.len() > 1 => {
                patterns.remove(index);
                patterns.get(index).or_else(|| patterns.last())
            }
            _ => return,
        };
        window.focus(&next.unwrap_or(&form.key).focus_handle(cx), cx);
        self.error = None;
        cx.notify();
    }

    fn detail_row(
        &self,
        index: usize,
        name: Option<&Entity<Editor>>,
        value: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = if name.is_some() {
            ui::t("Value")
        } else {
            ui::t("File patterns")
        };
        let removable = !matches!(self.form.as_ref().map(|form| &form.value), Some(Control::Patterns(patterns)) if patterns.len() == 1);
        let key = name.map(|name| {
            input_field(
                ("map-detail-key", name.entity_id()),
                ui::t("Parameter"),
                name,
                window,
                cx,
            )
        });
        let input = input_field(
            ("map-detail-value", value.entity_id()),
            label,
            value,
            window,
            cx,
        );
        let remove = IconButton::new(("map-detail-remove", value.entity_id()), IconName::Trash)
            .aria_label(format!("{} · {} {}", ui::t("Remove"), label, index + 1))
            .tab_index(0_isize)
            .disabled(!removable)
            .on_click(
                cx.listener(move |this, _, window, cx| this.remove_detail(index, window, cx)),
            );
        h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .children(key)
            .child(input)
            .child(
                div()
                    .debug_selector(move || format!("settings-map-remove-detail-{index}"))
                    .child(remove),
            )
            .into_any_element()
    }

    fn render_form(&self, form: &Form, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut body = v_flex()
            .id("map-form")
            .w_full()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .gap_2()
            .child(
                Label::new(ui::t("Name"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .debug_selector(|| "settings-map-name".into())
                    .w_full()
                    .flex_none()
                    .child(input_field(
                        "map-name",
                        ui::t("Name"),
                        &form.key,
                        window,
                        cx,
                    )),
            );
        if self.kind == Kind::Option && !matches!(form.value, Control::Nested) {
            let selected = match form.value {
                Control::Number(_) => 1,
                Control::Boolean(_) => 2,
                Control::Null => 3,
                _ => 0,
            };
            body = body.child(self.choices(
                [
                    ui::t("Text"),
                    ui::t("Number"),
                    ui::t("Boolean"),
                    ui::t("Null"),
                ],
                selected,
                cx,
            ));
        }
        if !matches!(
            form.value,
            Control::Nested | Control::Null | Control::Rule { .. }
        ) {
            body = body.child(
                Label::new(if self.kind == Kind::Patterns {
                    ui::t("File patterns")
                } else {
                    ui::t("Value")
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        match &form.value {
            Control::Rule {
                enabled,
                parameters,
            } => {
                let selected = match enabled {
                    None => 0,
                    Some(true) => 1,
                    Some(false) => 2,
                };
                body = body
                    .child(self.choices(
                        [None, Some(true), Some(false)].map(rule_state),
                        selected,
                        cx,
                    ))
                    .child(
                        Label::new(ui::t("Parameters"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                for (index, (key, value)) in parameters.iter().enumerate() {
                    body = body.child(self.detail_row(index, Some(key), value, window, cx));
                }
                body = body.child(self.add_button(ui::t("Add parameter"), cx));
            }
            Control::Text(editor) | Control::Number(editor) => {
                body = body.child(
                    div()
                        .debug_selector(|| "settings-map-value".into())
                        .w_full()
                        .flex_none()
                        .child(input_field("map-value", ui::t("Value"), editor, window, cx)),
                );
            }
            Control::Boolean(on) => {
                let state = if *on {
                    ToggleState::Selected
                } else {
                    ToggleState::Unselected
                };
                body = body.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Switch::new("map-bool", state)
                                .tab_index(0_isize)
                                .aria_label(ui::t("Value"))
                                .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                    if let Some(form) = &mut this.form {
                                        form.value =
                                            Control::Boolean(*state == ToggleState::Selected);
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(Label::new(if *on { ui::t("On") } else { ui::t("Off") })),
                );
            }
            Control::Null => {}
            Control::Nested => {
                body = body.child(
                    Label::new(ui::t("This value contains nested options")).color(Color::Muted),
                );
            }
            Control::Variable(Some(editor)) => {
                body = body.child(editor.clone());
            }
            Control::Variable(None) => {
                body = body.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_2()
                        .child(Label::new(ui::t("Keep current value")).color(Color::Muted))
                        .child(
                            Button::new("replace-variable", ui::t("Replace value"))
                                .tab_index(0_isize)
                                .style(ButtonStyle::Outlined)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(form) = &mut this.form {
                                        let editor = cx.new(VariableInput::new);
                                        window.focus(&editor.focus_handle(cx), cx);
                                        form.value = Control::Variable(Some(editor));
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }
            Control::Patterns(patterns) => {
                for (index, editor) in patterns.iter().enumerate() {
                    body = body.child(self.detail_row(index, None, editor, window, cx));
                }
                body = body.child(self.add_button(ui::t("Add pattern"), cx));
            }
        }
        body.vertical_scrollbar_for(&self.scroll, window, cx)
            .into_any_element()
    }
}

impl Render for MapEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.form {
            Some(form) => self.render_form(form, window, cx),
            None => self.list(window, cx),
        };
        v_flex()
            .id("map-editor")
            .debug_selector(|| "settings-map-editor".into())
            .role(Role::Dialog)
            .aria_label(self.title)
            .key_context("SettingsMap")
            .track_focus(&self.focus)
            .tab_group()
            .w(rems(28.)
                .to_pixels(window.rem_size())
                .min(window.viewport_size().width - px(32.)))
            .max_h(window.viewport_size().height * 0.76)
            .elevation_3(cx)
            .overflow_hidden()
            .p_3()
            .gap_2()
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if this.error.is_some() {
                    window.prevent_default();
                    cx.stop_propagation();
                } else {
                    this.dismiss(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel(window, cx)))
            .on_action(
                cx.listener(|this, _: &workspace::CloseWindow, window, cx| {
                    this.dismiss(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ApplySettings, window, cx| {
                if this.confirm(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &AcceptSettings, window, cx| {
                if this.confirm(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.select(this.selected + 1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.select(this.selected.saturating_sub(1), window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &menu::SelectFirst, window, cx| this.select(0, window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SelectLast, window, cx| {
                this.select(this.rows.len().saturating_sub(1), window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.form.is_some() {
                    this.confirm(window, cx);
                } else if this.focus.is_focused(window) {
                    this.open((!this.rows.is_empty()).then_some(this.selected), window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                if key.key == "tab"
                    && !key.modifiers.platform
                    && !key.modifiers.control
                    && !key.modifiers.alt
                {
                    if key.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    if !this.focus.contains_focused(window, cx) {
                        window.focus(&this.focus, cx);
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(Label::new(self.title).weight(gpui::FontWeight::SEMIBOLD))
            .child(body)
            .when_some(self.error, |this, message| {
                this.child(
                    div()
                        .id("map-error")
                        .debug_selector(|| "settings-map-error".into())
                        .role(Role::Alert)
                        .aria_label(message)
                        .child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .flex_none()
                    .when(self.form.is_none(), |footer| {
                        footer.child(
                            Button::new("add-map-entry", ui::t("Add"))
                                .tab_index(0_isize)
                                .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open(None, window, cx)),
                                ),
                        )
                    })
                    .child(div().flex_1())
                    .when(self.form.is_some(), |footer| {
                        footer.child(
                            Button::new("cancel-map-entry", ui::t("Cancel"))
                                .tab_index(0_isize)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.cancel(window, cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new("done-map-entry", ui::t("Done"))
                            .tab_index(0_isize)
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(window, cx);
                            })),
                    ),
            )
    }
}
