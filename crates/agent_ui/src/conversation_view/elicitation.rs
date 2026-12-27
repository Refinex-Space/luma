use acp_thread::{Elicitation, ElicitationEntryId, ElicitationStatus};
use agent_client_protocol::{schema::IndexMap, v2::schema as acp};
use collections::{HashMap, HashSet};
use component::{Component, ComponentScope, example_group_with_title, single_example};
use editor::Editor;
use futures::channel::oneshot;
use gpui::{AnyElement, App, Div, Empty, Entity, Focusable, Role, SharedString, Window, div};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use ui::{
    Button, Checkbox, ChoiceCard, Color, Icon, IconName, IconSize, Label, LabelSize, ToggleState,
    prelude::*,
};

#[derive(Clone)]
struct ElicitationOption {
    value: String,
    label: SharedString,
    description: Option<SharedString>,
}

fn has_flag(meta: &Option<acp::Meta>, key: &str) -> bool {
    meta.as_ref()
        .and_then(|meta| meta.get(key))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

struct CustomAnswer {
    editor: Entity<Editor>,
    selected: bool,
}

enum ElicitationFieldState {
    Text(Entity<Editor>),
    Boolean(Option<bool>),
    SingleSelect { value: Option<String> },
    MultiSelect(HashSet<String>),
}

#[derive(PartialEq, Eq)]
enum ElicitationFieldValue {
    Text(String),
    Boolean(Option<bool>),
    SingleSelect { value: Option<String> },
    MultiSelect(HashSet<String>),
}

#[derive(PartialEq, Eq)]
pub(crate) struct ElicitationFormSubmission {
    fields: HashMap<String, ElicitationFieldValue>,
    native: bool,
    custom_answers: HashMap<String, String>,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
}

pub(crate) struct ElicitationFormState {
    fields: HashMap<String, ElicitationFieldState>,
    native: bool,
    custom_answers: HashMap<String, CustomAnswer>,
    field_errors: HashMap<String, SharedString>,
    is_submitting: bool,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
}

impl ElicitationFormState {
    fn new(schema: &acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
        Self::with_v1_string_patterns(schema, BTreeMap::new(), true, window, cx)
    }

    pub(crate) fn with_v1_string_patterns(
        schema: &acp::ElicitationSchema,
        v1_string_patterns: BTreeMap<String, String>,
        native_provider: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let mut fields = HashMap::default();
        let native = native_provider && has_flag(&schema.meta, "luma.native");
        let mut custom_answers = HashMap::default();

        for (name, property) in &schema.properties {
            // The store rejects forms whose required properties can't be rendered, so these
            // are optional and left out of the form.
            if !acp_thread::is_renderable_elicitation_property(property) {
                continue;
            }
            let title = property_title(name, property);
            let field = match property {
                acp::ElicitationPropertySchema::String(schema) => {
                    let options = single_select_options(schema);
                    if options.is_empty() {
                        let pattern = v1_string_patterns.get(name).map(String::as_str);
                        let default = schema.default.as_ref().filter(|default| {
                            validate_string_value(title.clone(), schema, pattern, default).is_ok()
                        });
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::single_line(window, cx);
                            if let Some(default) = default {
                                editor.set_text(default.clone(), window, cx);
                            }
                            editor
                        });
                        ElicitationFieldState::Text(editor)
                    } else {
                        let value = single_select_default_value(schema, &options);
                        ElicitationFieldState::SingleSelect { value }
                    }
                }
                acp::ElicitationPropertySchema::Number(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_number_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Integer(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_integer_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Boolean(schema) => {
                    ElicitationFieldState::Boolean(schema.default)
                }
                acp::ElicitationPropertySchema::Array(schema) => {
                    ElicitationFieldState::MultiSelect(
                        multi_select_default_value(schema)
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                    )
                }
                _ => continue,
            };
            if native
                && match property {
                    acp::ElicitationPropertySchema::String(schema) => {
                        matches!(field, ElicitationFieldState::SingleSelect { .. })
                            && has_flag(&schema.meta, "luma.custom")
                    }
                    acp::ElicitationPropertySchema::Array(schema) => {
                        has_flag(&schema.meta, "luma.custom")
                    }
                    _ => false,
                }
            {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text(ui::t("Enter a custom answer"), window, cx);
                    editor
                });
                custom_answers.insert(
                    name.clone(),
                    CustomAnswer {
                        editor,
                        selected: false,
                    },
                );
            }
            fields.insert(name.clone(), field);
        }

        Self {
            fields,
            native,
            custom_answers,
            field_errors: HashMap::default(),
            is_submitting: false,
            v1_string_patterns: Arc::new(v1_string_patterns),
        }
    }

    fn snapshot(&self, cx: &App) -> ElicitationFormSubmission {
        ElicitationFormSubmission {
            native: self.native,
            custom_answers: self
                .custom_answers
                .iter()
                .filter(|(_, answer)| answer.selected)
                .map(|(name, answer)| (name.clone(), answer.editor.read(cx).text(cx)))
                .collect(),
            v1_string_patterns: self.v1_string_patterns.clone(),
            fields: self
                .fields
                .iter()
                .map(|(name, field)| {
                    let value = match field {
                        ElicitationFieldState::Text(editor) => {
                            ElicitationFieldValue::Text(editor.read(cx).text(cx))
                        }
                        ElicitationFieldState::Boolean(value) => {
                            ElicitationFieldValue::Boolean(*value)
                        }
                        ElicitationFieldState::SingleSelect { value } => {
                            ElicitationFieldValue::SingleSelect {
                                value: value.clone(),
                            }
                        }
                        ElicitationFieldState::MultiSelect(values) => {
                            ElicitationFieldValue::MultiSelect(values.clone())
                        }
                    };
                    (name.clone(), value)
                })
                .collect(),
        }
    }

    pub(crate) fn begin_submission(&mut self, cx: &App) -> Option<ElicitationFormSubmission> {
        if self.is_submitting {
            return None;
        }
        self.is_submitting = true;
        Some(self.snapshot(cx))
    }

    pub(crate) fn validation_matches_current_values(
        &mut self,
        submission: &ElicitationFormSubmission,
        cx: &App,
    ) -> bool {
        let is_current = self.is_submitting && self.snapshot(cx) == *submission;
        if !is_current {
            self.is_submitting = false;
        }
        is_current
    }

    #[cfg(test)]
    pub(crate) fn collect(
        &self,
        schema: &acp::ElicitationSchema,
        cx: &App,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        self.snapshot(cx).validate(schema)
    }

    pub(crate) fn set_errors(&mut self, errors: HashMap<String, SharedString>) {
        self.field_errors = errors;
        self.is_submitting = false;
    }

    pub(crate) fn set_field_error(
        &mut self,
        field_name: impl Into<String>,
        error: impl Into<SharedString>,
    ) {
        self.field_errors.insert(field_name.into(), error.into());
    }

    pub(crate) fn set_boolean(&mut self, field_name: &str, value: bool) {
        if let Some(ElicitationFieldState::Boolean(field)) = self.fields.get_mut(field_name) {
            *field = Some(value);
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn set_single_select(&mut self, field_name: &str, value: String) {
        if let Some(ElicitationFieldState::SingleSelect { value: selected }) =
            self.fields.get_mut(field_name)
        {
            *selected = Some(value);
            if let Some(answer) = self.custom_answers.get_mut(field_name) {
                answer.selected = false;
            }
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn set_custom_answer_selected(&mut self, field_name: &str, selected: bool) {
        let Some(answer) = self.custom_answers.get_mut(field_name) else {
            return;
        };
        answer.selected = selected;
        if selected
            && let Some(ElicitationFieldState::SingleSelect { value }) =
                self.fields.get_mut(field_name)
        {
            *value = None;
        }
        self.field_errors.remove(field_name);
    }

    pub(crate) fn set_multi_select(&mut self, field_name: &str, value: String, selected: bool) {
        if let Some(ElicitationFieldState::MultiSelect(values)) = self.fields.get_mut(field_name) {
            if selected {
                values.insert(value);
            } else {
                values.remove(&value);
            }
            self.field_errors.remove(field_name);
        }
    }
}

impl ElicitationFormSubmission {
    pub(crate) fn validate(
        &self,
        schema: &acp::ElicitationSchema,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        let required = schema.required.as_deref().unwrap_or_default();
        let mut content = IndexMap::new();
        let mut errors = HashMap::default();

        for (name, property) in &schema.properties {
            let is_required = required.iter().any(|required| required == name);
            let Some(field) = self.fields.get(name) else {
                continue;
            };
            let pattern = self.v1_string_patterns.get(name).map(String::as_str);
            let custom = self.custom_answers.get(name);
            if custom.is_some_and(|answer| answer.trim().is_empty()) {
                errors.insert(name.clone(), ui::t("Enter a custom answer").into());
                continue;
            }

            let field_content = match (property, field) {
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_string_value(
                            property_title(name, property),
                            schema,
                            pattern,
                            value,
                        )
                        .map(|()| Some(value.clone().into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::SingleSelect { value },
                ) => {
                    if let Some(answer) = custom {
                        validate_string_value(
                            property_title(name, property),
                            schema,
                            pattern,
                            answer,
                        )
                        .map(|()| Some(answer.clone().into()))
                    } else if let Some(value) = value {
                        validate_single_select_value(property_title(name, property), schema, value)
                            .and_then(|()| {
                                validate_string_value(
                                    property_title(name, property),
                                    schema,
                                    pattern,
                                    value,
                                )
                            })
                            .map(|()| Some(value.clone().into()))
                    } else if is_required {
                        Err(ui::t("Select an answer").into())
                    } else {
                        Ok(None)
                    }
                }
                (
                    acp::ElicitationPropertySchema::Number(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_number_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Integer(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_integer_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Boolean(_),
                    ElicitationFieldValue::Boolean(value),
                ) => match value {
                    Some(answer) => Ok(Some((*answer).into())),
                    None if is_required => Err(ui::t("Select an answer").into()),
                    None => Ok(None),
                },
                (
                    acp::ElicitationPropertySchema::Array(schema),
                    ElicitationFieldValue::MultiSelect(selected),
                ) => {
                    let mut values = multi_select_options(schema)
                        .into_iter()
                        .filter_map(|option| {
                            selected.contains(&option.value).then_some(option.value)
                        })
                        .collect::<Vec<_>>();
                    if self.native {
                        if let Some(answer) = custom
                            && !values.contains(answer)
                        {
                            values.push(answer.clone());
                        }
                    } else {
                        values.sort();
                    }
                    if values.is_empty() && !is_required {
                        Ok(None)
                    } else if values.is_empty() {
                        Err(ui::t("Select at least one answer").into())
                    } else if schema
                        .min_items
                        .is_some_and(|min_items| values.len() < min_items as usize)
                    {
                        Err(
                            format!("{} needs more selections", property_title(name, property))
                                .into(),
                        )
                    } else if schema
                        .max_items
                        .is_some_and(|max_items| values.len() > max_items as usize)
                    {
                        Err(
                            format!("{} has too many selections", property_title(name, property))
                                .into(),
                        )
                    } else {
                        Ok(Some(values.into()))
                    }
                }
                _ => Ok(None),
            };

            match field_content {
                Ok(Some(value)) => {
                    content.insert(name.clone(), value);
                }
                Ok(None) => {}
                Err(error) => {
                    errors.insert(name.clone(), error);
                }
            }
        }

        if errors.is_empty() {
            Ok(content)
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyUpEvent, Keystroke, PlatformInput, TestAppContext, VisualTestContext};
    use std::cell::RefCell;

    struct TestElicitationView {
        elicitation: Elicitation,
        form_state: ElicitationFormState,
        events: Rc<RefCell<Vec<String>>>,
    }

    impl TestElicitationView {
        fn new(schema: acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
            Self {
                form_state: ElicitationFormState::new(&schema, window, cx),
                elicitation: Elicitation {
                    id: ElicitationEntryId("keyboard-test".into()),
                    request: acp::CreateElicitationRequest::new(
                        acp::ElicitationFormMode::new(preview_request_scope(0), schema),
                        "Choose an answer.",
                    ),
                    v1_string_patterns: BTreeMap::new(),
                    status: pending_status(),
                },
                events: Rc::default(),
            }
        }

        fn editor(&self, field_name: &str) -> Entity<Editor> {
            match self.form_state.fields.get(field_name) {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field named {field_name}"),
            }
        }
    }

    impl Render for TestElicitationView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let response_handler = |response: &'static str| -> RespondHandler {
                let events = self.events.clone();
                let expected_id = self.elicitation.id.clone();
                Rc::new(move |id, _, _| {
                    assert_eq!(id, expected_id);
                    events.borrow_mut().push(response.into());
                })
            };
            let handlers = ElicitationCardHandlers {
                on_sign_in: None,
                on_submit: response_handler("submit"),
                on_decline: response_handler("decline"),
                on_cancel: response_handler("cancel"),
                on_dismiss_url: response_handler("dismiss"),
                on_open_url: {
                    let events = self.events.clone();
                    let expected_id = self.elicitation.id.clone();
                    Rc::new(move |id, url, _, _| {
                        assert_eq!(id, expected_id);
                        events.borrow_mut().push(format!("open: {url}"));
                    })
                },
                on_boolean_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, _| {
                        events.borrow_mut().push(format!("{name}: {value}"));
                    })
                },
                on_single_select_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, _| {
                        events.borrow_mut().push(format!("{name}: {value}"));
                    })
                },
                on_custom_answer_change: Rc::new(|_, _, _, _| {}),
                on_multi_select_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, selected, _| {
                        events
                            .borrow_mut()
                            .push(format!("{name}: {value} = {selected}"));
                    })
                },
            };

            div()
                .key_context("AcpThread")
                .on_action(|_: &crate::CycleModeSelector, _, _| {
                    panic!("form navigation must not cycle the agent mode");
                })
                .on_action(|_: &zed_actions::agent::Chat, _, _| {
                    panic!("form submission must not send a chat message");
                })
                .child(
                    ElicitationCard::new(
                        0,
                        &self.elicitation,
                        "Claude Code".into(),
                        Some(&self.form_state),
                        handlers,
                    )
                    .render(cx),
                )
        }
    }

    fn init_keyboard_test(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
    }

    fn press_keys(cx: &mut VisualTestContext, keys: &str) {
        for key in keys.split_whitespace() {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                // Click handlers activate buttons on key release, not key press.
                window.dispatch_event(
                    PlatformInput::KeyUp(KeyUpEvent {
                        keystroke: Keystroke::parse_with_os(key, cx.platform_info().os)
                            .expect("valid test keystroke"),
                    }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn form_text_fields_submit_on_enter(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("other", true)
                    .property("count", acp::IntegerPropertySchema::new(), true)
                    .property("amount", acp::NumberPropertySchema::new(), true),
                window,
                cx,
            )
        });
        let events = view.read_with(cx, |view, _| view.events.clone());

        for (field_name, value) in [
            ("other", "  My answer  "),
            ("count", "2"),
            ("amount", "1.5"),
        ] {
            let editor = view.read_with(cx, |view, _| view.editor(field_name));
            cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
            cx.simulate_input(value);
            press_keys(cx, "enter");
            assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), value);
        }
        assert_eq!(*events.borrow(), ["submit", "submit", "submit"]);

        view.update(cx, |view, cx| {
            assert!(view.form_state.begin_submission(cx).is_some());
            cx.notify();
        });
        press_keys(cx, "enter");
        assert_eq!(events.borrow().len(), 3);
    }

    #[gpui::test]
    fn form_tab_navigation_reaches_fields_and_actions(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("first", false)
                    .string("other", false),
                window,
                cx,
            )
        });
        let (first, other, events) = view.read_with(cx, |view, _| {
            (
                view.editor("first"),
                view.editor("other"),
                view.events.clone(),
            )
        });
        cx.update(|window, cx| window.focus(&first.focus_handle(cx), cx));

        press_keys(cx, "tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(first.focus_handle(cx).is_focused(window)));

        press_keys(cx, "tab tab");
        let submit_focus =
            cx.update(|window, cx| window.focused(cx).expect("Submit should be focused"));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(submit_focus.is_focused(window)));
        press_keys(cx, "enter tab enter tab space");
        assert_eq!(*events.borrow(), ["submit", "decline", "cancel"]);

        press_keys(cx, "shift-tab space");
        assert_eq!(*events.borrow(), ["submit", "decline", "cancel", "decline"]);
        let decline_focus =
            cx.update(|window, cx| window.focused(cx).expect("Decline should be focused"));

        cx.update(|window, cx| window.focus(&submit_focus, cx));
        view.update(cx, |view, cx| {
            assert!(view.form_state.begin_submission(cx).is_some());
            cx.notify();
        });
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(decline_focus.is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(decline_focus.is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));

        view.update(cx, |view, cx| {
            view.form_state.set_errors(HashMap::default());
            cx.notify();
        });
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(submit_focus.is_focused(window)));
    }

    #[gpui::test]
    fn form_choices_are_keyboard_accessible(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("answer", false)
                    .property("boolean", acp::BooleanPropertySchema::new(), false)
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .property(
                        "multiple",
                        acp::MultiSelectPropertySchema::new(vec!["first".into(), "second".into()]),
                        false,
                    ),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("answer"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        press_keys(
            cx,
            "tab space tab enter tab space tab space tab enter tab enter",
        );
        assert_eq!(
            *events.borrow(),
            [
                "boolean: true",
                "choice: first",
                "choice: second",
                "multiple: first = true",
                "multiple: second = true",
                "submit",
            ]
        );
    }

    #[gpui::test]
    fn form_boolean_requires_a_choice_and_escape_cancels(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("other", false)
                    .property("enabled", acp::BooleanPropertySchema::new(), true),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        press_keys(cx, "tab tab space shift-tab enter");
        assert_eq!(*events.borrow(), ["enabled: false", "enabled: true"]);
        press_keys(cx, "escape");
        assert_eq!(
            *events.borrow(),
            ["enabled: false", "enabled: true", "cancel"]
        );
    }

    #[gpui::test]
    fn credential_forms_hide_fields_and_reject_submission(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new().string("api_key", true),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("blocked-credential-form").is_some());
        assert!(cx.debug_bounds("elicitation-field-api_key").is_none());
        assert!(!view.read_with(cx, |view, _| can_submit(&view.elicitation)));
        view.update(cx, |view, _| {
            let field = acp::StringPropertySchema::new().one_of(vec![
                acp::EnumOption::new("auth", "Other").description("Enter your password"),
            ]);
            view.elicitation.request.mode = acp::ElicitationFormMode::new(
                preview_request_scope(1),
                acp::ElicitationSchema::new().property("choice", field, true),
            )
            .into();
            assert!(!can_submit(&view.elicitation));
        });
    }

    #[test]
    fn sign_in_urls_are_bound_to_live_requests_and_safe_destinations() {
        for (candidate, accepted) in [
            ("https://example.test/device", true),
            ("http://127.0.0.1:9000/device", true),
            ("http://example.test/insecure", false),
            ("https://wrong@fake.test", false),
            ("file:///tmp/login", false),
        ] {
            let mut item = Elicitation {
                id: ElicitationEntryId("sign-in-test".into()),
                request: acp::CreateElicitationRequest::new(
                    acp::ElicitationUrlMode::new(
                        preview_request_scope(0),
                        acp::ElicitationId::new("device"),
                        candidate,
                    ),
                    "Authorize this request",
                ),
                v1_string_patterns: BTreeMap::new(),
                status: pending_status(),
            };
            assert_eq!(can_open_url(&item, candidate), accepted);
            assert_eq!(can_submit(&item), accepted);
            assert!(!can_open_url(&item, "https://other.test/device"));
            item.status = ElicitationStatus::Canceled;
            assert!(!can_open_url(&item, candidate));
        }
    }

    #[gpui::test]
    fn tab_navigation_between_form_and_url_cards(cx: &mut TestAppContext) {
        struct Cards {
            form: Entity<TestElicitationView>,
            url: Entity<TestElicitationView>,
        }

        impl Render for Cards {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                v_flex().child(self.form.clone()).child(self.url.clone())
            }
        }

        init_keyboard_test(cx);
        let (cards, cx) = cx.add_window_view(|window, cx| Cards {
            form: cx.new(|cx| {
                TestElicitationView::new(
                    acp::ElicitationSchema::new().string("other", false),
                    window,
                    cx,
                )
            }),
            url: cx.new(|cx| {
                let mut view = TestElicitationView::new(acp::ElicitationSchema::new(), window, cx);
                view.elicitation.id = ElicitationEntryId("url-test".into());
                view.elicitation.request = acp::CreateElicitationRequest::new(
                    acp::ElicitationUrlMode::new(
                        preview_request_scope(1),
                        acp::ElicitationId::new("url-test"),
                        "https://example.com/authorize",
                    ),
                    "Authorize access.",
                );
                view
            }),
        });
        let (form, url) = cards.read_with(cx, |cards, _| (cards.form.clone(), cards.url.clone()));
        let (editor, form_events) =
            form.read_with(cx, |form, _| (form.editor("other"), form.events.clone()));
        let url_events = url.read_with(cx, |url, _| url.events.clone());
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));

        press_keys(cx, "tab tab tab enter");
        assert_eq!(*form_events.borrow(), ["cancel"]);
        press_keys(cx, "tab enter");
        assert_eq!(
            *url_events.borrow(),
            ["open: https://example.com/authorize", "submit"]
        );

        press_keys(cx, "shift-tab enter");
        assert_eq!(*form_events.borrow(), ["cancel", "cancel"]);
        press_keys(cx, "shift-tab shift-tab enter");
        assert_eq!(*form_events.borrow(), ["cancel", "cancel", "submit"]);
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));

        url.update(cx, |url, cx| {
            url.elicitation.status = ElicitationStatus::Accepted;
            cx.notify();
        });
        press_keys(cx, "tab tab tab tab enter tab enter");
        assert_eq!(
            *url_events.borrow(),
            [
                "open: https://example.com/authorize",
                "submit",
                "open: https://example.com/authorize",
                "dismiss",
            ]
        );
        assert_eq!(*form_events.borrow(), ["cancel", "cancel", "submit"]);
    }

    #[test]
    fn answer_summary_includes_only_public_option_labels() {
        let schema = acp::ElicitationSchema::new()
            .property(
                "flavor",
                acp::StringPropertySchema::new()
                    .title("Build")
                    .one_of(vec![acp::EnumOption::new("prod-id", "Release")]),
                true,
            )
            .property(
                "tools",
                acp::MultiSelectPropertySchema::titled(vec![acp::EnumOption::new(
                    "fmt-id", "Format",
                )]),
                true,
            )
            .string("note", false);
        let content = IndexMap::from([
            ("flavor".to_owned(), "prod-id".into()),
            (
                "tools".to_owned(),
                vec!["fmt-id".to_owned(), "Unlisted".to_owned()].into(),
            ),
            ("note".to_owned(), "Free-form input".into()),
        ]);
        let summary = answer_summary(&schema, &content);
        assert_eq!(
            summary
                .iter()
                .map(|line| line.as_ref())
                .collect::<Vec<&str>>(),
            ["Build · Release", "tools · Format"]
        );
    }

    #[test]
    fn string_validation_rejects_email_format_mismatch() {
        let schema = acp::StringPropertySchema::email();

        validate_string_value("Email".into(), &schema, None, "user@example.com")
            .expect("valid email should be accepted");
        assert_eq!(
            validate_string_value("Email".into(), &schema, None, "not-an-email")
                .expect_err("invalid email should be rejected")
                .to_string(),
            "Email must be an email address"
        );

        let format = acp::StringFormat::Other("future-email".into());
        assert_eq!(string_format_json_name(&format), None);
        assert_eq!(string_format_label(&format), None);
        let schema = acp::StringPropertySchema::new().format(format);
        validate_string_value("Email".into(), &schema, None, "not-an-email")
            .expect("unknown formats should be annotations");

        let pattern = Some("^prod-[0-9]+$");
        validate_string_value("Email".into(), &schema, pattern, "prod-42")
            .expect("known constraints should still apply alongside unknown formats");
        assert_eq!(
            validate_string_value("Email".into(), &schema, pattern, "not-an-email")
                .expect_err("unknown formats should not bypass known constraints")
                .to_string(),
            "Email does not match the requested pattern"
        );
    }

    #[test]
    fn string_validation_only_uses_v1_patterns() {
        use acp_thread::elicitation::{ElicitationRequest, request_from_v1};

        let request = serde_json::json!({
            "mode": "form",
            "sessionId": "session",
            "message": "Choose an environment",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "environment": { "type": "string", "minLength": 3, "pattern": "^prod-[0-9]+$" }
                }
            }
        });
        let legacy = request_from_v1(serde_json::from_value(request.clone()).expect("v1 request"))
            .expect("converted v1 request");
        let current = ElicitationRequest::from(
            serde_json::from_value::<acp::CreateElicitationRequest>(request).expect("v2 request"),
        );
        for (request, accepts_other_environment) in [(legacy, false), (current, true)] {
            let acp::ElicitationMode::Form(mode) = request.request.mode else {
                panic!("expected form");
            };
            let mut submission = ElicitationFormSubmission {
                native: false,
                custom_answers: HashMap::default(),
                fields: HashMap::default(),
                v1_string_patterns: Arc::new(request.v1_string_patterns),
            };
            for (value, valid) in [
                ("prod-42", true),
                ("dev-42", accepts_other_environment),
                ("x", false),
            ] {
                submission.fields.insert(
                    "environment".into(),
                    ElicitationFieldValue::Text(value.into()),
                );
                assert_eq!(submission.validate(&mode.requested_schema).is_ok(), valid);
            }
        }
    }

    #[test]
    fn string_validation_supports_bounded_advanced_patterns() {
        let schema = acp::StringPropertySchema::new();
        let pattern = Some(r"^prod-(?=[0-9]+$)([0-9])\1$");

        validate_string_value("Environment".into(), &schema, pattern, "prod-44")
            .expect("lookahead and backreference should be accepted");
        assert_eq!(
            validate_string_value("Environment".into(), &schema, pattern, "prod-45")
                .expect_err("backreference mismatch should be rejected")
                .to_string(),
            "Environment does not match the requested pattern"
        );
    }

    #[test]
    fn string_validation_rejects_patterns_outside_resource_limits() {
        let schema = acp::StringPropertySchema::new();
        let oversized_pattern = "a".repeat(MAX_ELICITATION_PATTERN_BYTES + 1);
        assert_eq!(
            validate_string_value("Value".into(), &schema, Some(&oversized_pattern), "a")
                .expect_err("oversized pattern should be rejected")
                .to_string(),
            "Value has an invalid validation pattern"
        );

        let oversized_value = "a".repeat(MAX_ELICITATION_PATTERN_INPUT_BYTES + 1);
        assert_eq!(
            validate_string_value("Value".into(), &schema, Some(".*"), &oversized_value)
                .expect_err("oversized pattern input should be rejected")
                .to_string(),
            "Value is too long to validate safely"
        );
    }

    #[test]
    fn number_validation_rejects_non_finite_values() {
        let schema = acp::NumberPropertySchema::new();

        assert_eq!(
            validate_number_value("Amount".into(), &schema, "42.5")
                .expect("finite number should be accepted"),
            42.5
        );

        for value in ["NaN", "inf", "-inf", "1e309"] {
            assert_eq!(
                validate_number_value("Amount".into(), &schema, value)
                    .expect_err("non-finite number should be rejected")
                    .to_string(),
                "Amount must be a finite number"
            );
        }
    }

    #[test]
    fn should_render_pending_and_accepted_url_elicitations() {
        let pending = Elicitation {
            id: ElicitationEntryId("pending".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(0),
                    acp::ElicitationSchema::new(),
                ),
                "Review this request.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(should_render_elicitation(&pending));

        let accepted_url = Elicitation {
            id: ElicitationEntryId("accepted-url".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationUrlMode::new(
                    preview_request_scope(1),
                    acp::ElicitationId::new("accepted-url"),
                    "https://auth.example.com/device",
                ),
                "Authorize Luma in your browser.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(should_render_elicitation(&accepted_url));

        let accepted_form = Elicitation {
            id: ElicitationEntryId("accepted-form".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(2),
                    acp::ElicitationSchema::new(),
                ),
                "Review this request.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(!should_render_elicitation(&accepted_form));

        let pending_unknown = Elicitation {
            id: ElicitationEntryId("pending-unknown".into()),
            request: acp::CreateElicitationRequest::new(
                acp::OtherElicitationMode::new("future", preview_request_scope(3), IndexMap::new()),
                "Use a future input mode.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(!should_render_elicitation(&pending_unknown));
    }

    #[test]
    fn url_host_presentation_highlights_destination_and_suspicious_idn() {
        assert_eq!(
            url_host_presentation("https://auth.example.com/device"),
            Some(UrlHostPresentation {
                host: "auth.example.com".to_string(),
                suspicious_decoded_host: None,
            })
        );
        assert_eq!(
            url_host_presentation("https://xn--pple-43d.com/device"),
            Some(UrlHostPresentation {
                host: "xn--pple-43d.com".to_string(),
                suspicious_decoded_host: Some("\u{0430}pple.com".to_string()),
            })
        );
    }

    #[test]
    fn display_url_segments_never_elide_url_characters() {
        let url = format!(
            "https://auth.example.com/oauth/authorize?state={}",
            "a".repeat(MAX_URL_DISPLAY_SEGMENT_CHARS * 2)
        );

        let display_url_segments = display_url_segments(&url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert!(display_url_segments.len() > 1);
        assert!(
            !display_url_segments
                .iter()
                .any(|segment| segment.contains('…'))
        );
        assert!(
            display_url_segments
                .iter()
                .all(|segment| segment.chars().count() <= MAX_URL_DISPLAY_SEGMENT_CHARS)
        );
        assert_eq!(display_url_segments.concat(), url);
    }

    #[test]
    fn display_url_segments_use_larger_url_boundaries() {
        let url = "https://auth.example.com/oauth/authorize?client_id=zed-desktop&scope=repository";

        let display_url_segments = display_url_segments(url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert_eq!(display_url_segments.concat(), url);
        assert_eq!(display_url_segments[0], "https://auth.example.com/");
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('?'))
        );
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('&'))
        );
    }

    #[test]
    fn single_select_options_include_titled_descriptions() {
        let schema = acp::StringPropertySchema::new().one_of(vec![
            acp::EnumOption::new("production", "Production").description("Use live resources"),
        ]);

        let options = single_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("expected one option, got {}", options.len());
        };
        assert_eq!(option.value, "production");
        assert_eq!(option.label.to_string(), "Production");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("Use live resources".to_string())
        );
    }

    #[test]
    fn multi_select_options_include_titled_descriptions() {
        let schema = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "Repository Access")
                .description("Read and update repositories"),
        ]);

        let options = multi_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("expected one option, got {}", options.len());
        };
        assert_eq!(option.value, "repository");
        assert_eq!(option.label.to_string(), "Repository Access");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("Read and update repositories".to_string())
        );
    }

    #[gpui::test]
    async fn form_state_preserves_string_whitespace(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        let metadata = |level: &str| {
            serde_json::Map::from_iter([(
                "fixture".into(),
                serde_json::json!({"level": level, "nested": [null, {"enabled": true}]}),
            )])
        };
        let mut scopes = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "Repository")
                .description("Read repositories")
                .meta(metadata("item-choice")),
        ])
        .default_value(vec!["repository".into()])
        .meta(metadata("array-property"));
        let acp::MultiSelectItems::Titled(items) = &mut scopes.items else {
            panic!("expected titled items");
        };
        items.meta = Some(metadata("items"));
        let schema = acp::ElicitationSchema::new()
            .meta(metadata("schema"))
            .property(
                "token",
                acp::StringPropertySchema::new()
                    .title("Token")
                    .default_value("  secret  ")
                    .format(acp::StringFormat::Other("future-token".into()))
                    .meta(metadata("string-property")),
                true,
            )
            .property(
                "environment",
                acp::StringPropertySchema::new()
                    .one_of(vec![
                        acp::EnumOption::new("production", "Production")
                            .description("Use live resources")
                            .meta(metadata("choice")),
                    ])
                    .meta(metadata("select-property")),
                true,
            )
            .property("scopes", scopes, true);
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(preview_request_scope(0), schema),
            "Provide a token and access choices",
        )
        .meta(metadata("request"));
        let expected_content = IndexMap::from([
            (
                "token".into(),
                acp::ElicitationContentValue::from("  secret  "),
            ),
            (
                "environment".into(),
                acp::ElicitationContentValue::from("production"),
            ),
            (
                "scopes".into(),
                acp::ElicitationContentValue::from(vec!["repository".to_string()]),
            ),
        ]);
        let store = cx.update(|cx| cx.new(|_| acp_thread::ElicitationStore::default()));
        let (elicitation_id, response_task) = store.update(cx, |store, cx| {
            store
                .request_elicitation_with_id(request.clone(), cx)
                .expect("form request should be accepted")
        });

        cx.add_window(|window, cx| {
            let schema = store.read_with(cx, |store, _cx| {
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("stored form");
                assert_eq!(elicitation.request, request);
                let acp::ElicitationMode::Form(mode) = &elicitation.request.mode else {
                    panic!("expected form mode");
                };
                mode.requested_schema.clone()
            });
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(matches!(
                form_state.fields.get("token"),
                Some(ElicitationFieldState::Text(_))
            ));
            form_state.set_single_select("environment", "production".to_owned());
            let submission = form_state
                .begin_submission(cx)
                .expect("submission should start");
            let content = submission
                .validate(&schema)
                .expect("unknown format annotations should not reject valid existing fields");
            assert_eq!(
                content.keys().collect::<Vec<_>>(),
                ["token", "environment", "scopes"]
            );
            assert!(form_state.validation_matches_current_values(&submission, cx));
            assert_eq!(content, expected_content);
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(
                    &elicitation_id,
                    acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                        acp::ElicitationAcceptAction::new().content(content),
                    )),
                    cx,
                );
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("submitted form");
                assert_eq!(elicitation.request, request);
                assert!(matches!(elicitation.status, ElicitationStatus::Accepted));
            });

            Editor::single_line(window, cx)
        });
        assert_eq!(
            response_task.await,
            acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                acp::ElicitationAcceptAction::new().content(expected_content),
            ))
        );
    }

    #[gpui::test]
    fn form_state_prevents_duplicate_submissions(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().string("name", true);
            let mut form_state = ElicitationFormState::new(&schema, window, cx);

            assert!(form_state.begin_submission(cx).is_some());
            assert!(form_state.begin_submission(cx).is_none());

            form_state.set_errors(HashMap::default());
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_validation_for_stale_values(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "name",
                acp::StringPropertySchema::new().default_value("before"),
                true,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            let submission = form_state
                .begin_submission(cx)
                .expect("first submission should start");
            let editor = match form_state.fields.get("name") {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field"),
            };

            editor.update(cx, |editor, cx| editor.set_text("after", window, cx));

            assert!(!form_state.validation_matches_current_values(&submission, cx));
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_invalid_optional_single_select_default(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                false,
            );
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid optional default should be ignored");

            assert_eq!(content.get("environment"), None);

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_skips_unrenderable_optional_properties_and_invalid_defaults(
        cx: &mut TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema: acp::ElicitationSchema = serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "when": {"type": "_future"},
                    "labels": {"type": "array", "items": {"type": "_future"}},
                    "code": {"type": "string", "minLength": 4, "default": "abc"},
                    "count": {"type": "integer", "minimum": 1, "default": 0},
                    "ratio": {"type": "number", "maximum": 1, "default": 2},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["a", "b"]},
                        "default": ["a", "c"],
                    },
                },
            }))
            .expect("form schema");
            let form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(!form_state.fields.contains_key("when"));
            assert!(!form_state.fields.contains_key("labels"));
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid defaults should be ignored");

            assert!(content.is_empty(), "{content:?}");

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn unanswered_choices_require_explicit_input_in_acp_forms(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new()
                .property(
                    "account",
                    acp::StringPropertySchema::new()
                        .enum_values(vec!["work".into(), "personal".into()]),
                    true,
                )
                .property("enabled", acp::BooleanPropertySchema::new(), true)
                .property(
                    "tools",
                    acp::MultiSelectPropertySchema::new(vec!["check".into()]),
                    true,
                );
            let mut state = ElicitationFormState::new(&schema, window, cx);
            let errors = state.collect(&schema, cx).expect_err("missing answers");
            assert_eq!(errors.len(), 3);
            state.set_boolean("enabled", false);
            state.set_single_select("account", "personal".into());
            state.set_multi_select("tools", "check".into(), true);
            let content = state.collect(&schema, cx).expect("explicit choices");
            assert_eq!(content.get("enabled"), Some(&false.into()));
            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn native_form_required_choices_do_not_answer_themselves(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.add_window(|window, cx| {
            let choose =
                acp::StringPropertySchema::new().enum_values(vec!["first".into(), "second".into()]);
            let schema = acp::ElicitationSchema::new()
                .meta(acp::Meta::from_iter([("luma.native".into(), true.into())]))
                .property("target", choose.clone(), true)
                .property(
                    "scopes",
                    acp::MultiSelectPropertySchema::new(vec!["check".into(), "test".into()]),
                    true,
                )
                .property("preset", choose.default_value("second"), true);
            let mut form = ElicitationFormState::new(&schema, window, cx);
            let errors = form
                .collect(&schema, cx)
                .expect_err("a required choice needs an answer");
            assert!(errors.contains_key("target"));
            assert!(errors.contains_key("scopes"));
            assert!(!errors.contains_key("preset"));
            form.set_single_select("target", "second".into());
            form.set_multi_select("scopes", "check".into(), true);
            let answer = form.collect(&schema, cx).expect("valid answers");
            assert_eq!(
                answer.get("preset"),
                Some(&acp::ElicitationContentValue::from("second"))
            );
            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn native_form_custom_values_respect_exclusivity_patterns_and_limits(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.add_window(|window, cx| {
            let custom = acp::Meta::from_iter([("luma.custom".into(), true.into())]);
            let schema = acp::ElicitationSchema::new()
                .meta(acp::Meta::from_iter([("luma.native".into(), true.into())]))
                .property(
                    "route",
                    acp::StringPropertySchema::new()
                        .one_of(vec![acp::EnumOption::new("test-1", "Test")])
                        .meta(custom.clone()),
                    true,
                )
                .property(
                    "scope",
                    acp::MultiSelectPropertySchema::titled(vec![
                        acp::EnumOption::new("unit", "Unit"),
                        acp::EnumOption::new("integration", "Integration"),
                    ])
                    .min_items(2)
                    .max_items(2)
                    .meta(custom),
                    true,
                );
            let mut state = ElicitationFormState::with_v1_string_patterns(
                &schema,
                BTreeMap::from([("route".into(), "^test-[0-9]+$".into())]),
                true,
                window,
                cx,
            );
            let single = state
                .custom_answers
                .get("route")
                .expect("custom radio")
                .editor
                .clone();
            let multiple = state
                .custom_answers
                .get("scope")
                .expect("custom checkbox")
                .editor
                .clone();
            state.set_single_select("route", "test-1".into());
            state.set_custom_answer_selected("route", true);
            state.set_multi_select("scope", "unit".into(), true);
            state.set_custom_answer_selected("scope", true);
            single.update(cx, |editor, cx| editor.set_text("invalid", window, cx));
            multiple.update(cx, |editor, cx| editor.set_text("  ", window, cx));
            let errors = state
                .collect(&schema, cx)
                .expect_err("invalid custom values");
            assert!(errors.contains_key("route"));
            assert!(errors.contains_key("scope"));
            single.update(cx, |editor, cx| editor.set_text("test-42", window, cx));
            multiple.update(cx, |editor, cx| editor.set_text("manual", window, cx));
            let submission = state.begin_submission(cx).expect("first submission");
            let values = submission
                .validate(&schema)
                .expect("accept both custom values");
            assert_eq!(
                values.get("route"),
                Some(&acp::ElicitationContentValue::from("test-42"))
            );
            assert_eq!(
                values.get("scope"),
                Some(&acp::ElicitationContentValue::StringArray(vec![
                    "unit".into(),
                    "manual".into()
                ]))
            );
            assert!(state.begin_submission(cx).is_none());
            multiple.update(cx, |editor, cx| editor.set_text("other", window, cx));
            assert!(!state.validation_matches_current_values(&submission, cx));
            state.set_single_select("route", "test-1".into());
            state.set_multi_select("scope", "integration".into(), true);
            assert!(
                state
                    .collect(&schema, cx)
                    .expect_err("maxItems includes custom text")
                    .contains_key("scope")
            );
            state.set_custom_answer_selected("scope", false);
            let values = state.collect(&schema, cx).expect("return to presets");
            assert_eq!(
                values.get("route"),
                Some(&acp::ElicitationContentValue::from("test-1"))
            );
            assert_eq!(
                values.get("scope"),
                Some(&acp::ElicitationContentValue::StringArray(vec![
                    "unit".into(),
                    "integration".into()
                ]))
            );

            let mut acp_form = ElicitationFormState::with_v1_string_patterns(
                &schema,
                BTreeMap::default(),
                false,
                window,
                cx,
            );
            assert!(
                acp_form.custom_answers.is_empty(),
                "external metadata cannot enable native behavior"
            );
            acp_form.set_multi_select("scope", "unit".into(), true);
            acp_form.set_multi_select("scope", "integration".into(), true);
            let missing = acp_form
                .collect(&schema, cx)
                .expect_err("no preset was supplied");
            assert!(missing.contains_key("route"));
            acp_form.set_single_select("route", "test-1".into());
            let values = acp_form
                .collect(&schema, cx)
                .expect("explicit ACP option without the native custom input");
            assert_eq!(
                values.get("route"),
                Some(&acp::ElicitationContentValue::from("test-1"))
            );
            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_rejects_invalid_required_single_select_default(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                true,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            let errors = form_state
                .collect(&schema, cx)
                .expect_err("invalid preset requires an explicit choice");
            assert!(errors.contains_key("environment"));
            form_state.set_single_select("environment", "production".into());
            let content = form_state
                .collect(&schema, cx)
                .expect("explicit choice is valid");

            assert_eq!(
                content.get("environment"),
                Some(&acp::ElicitationContentValue::String(
                    "production".to_string()
                ))
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_rejects_invalid_single_select_value(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()]),
                false,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            form_state.set_single_select("environment", "development".to_string());

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("invalid selected value should be rejected");
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "Environment must be one of the provided options"
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_reports_all_validation_errors(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new()
                .string("account", true)
                .property(
                    "age",
                    acp::IntegerPropertySchema::new().title("Age").minimum(18),
                    true,
                )
                .property(
                    "environment",
                    acp::StringPropertySchema::new()
                        .title("Environment")
                        .enum_values(vec!["production".to_string(), "staging".to_string()]),
                    false,
                );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            if let Some(ElicitationFieldState::Text(editor)) = form_state.fields.get("age") {
                editor.update(cx, |editor, cx| editor.set_text("abc", window, cx));
            }
            form_state.set_single_select("environment", "development".to_string());

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("all invalid fields should be reported");
            assert_eq!(
                errors
                    .get("account")
                    .expect("account should have an error")
                    .to_string(),
                "account is required"
            );
            assert_eq!(
                errors
                    .get("age")
                    .expect("age should have an error")
                    .to_string(),
                "Age must be an integer"
            );
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "Environment must be one of the provided options"
            );

            Editor::single_line(window, cx)
        });
    }
}

#[derive(RegisterComponent)]
pub struct ElicitationCardPreview;

impl Component for ElicitationCardPreview {
    fn scope() -> ComponentScope {
        ComponentScope::Agent
    }

    fn description() -> &'static str {
        "ACP elicitation request cards as rendered in the agent panel."
    }

    fn preview(window: &mut Window, cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .children([
                example_group_with_title(
                    "Form Requests",
                    vec![
                        single_example(
                            "Pending Form",
                            render_form_preview(0, pending_status(), &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "Validation Errors",
                            render_form_preview(
                                1,
                                pending_status(),
                                &[
                                    ("account_name", "Account name is required"),
                                    ("environment", "Choose an environment"),
                                    ("scopes", "Choose at least one access scope"),
                                ],
                                window,
                                cx,
                            ),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "URL Requests",
                    vec![
                        single_example(
                            "URL Consent",
                            render_url_preview(3, pending_status(), window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "Terminal States",
                    vec![
                        single_example(
                            "Declined",
                            render_form_preview(6, ElicitationStatus::Declined, &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "Canceled",
                            render_form_preview(7, ElicitationStatus::Canceled, &[], window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
            ])
            .into_any_element()
    }
}

fn render_form_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    field_errors: &[(&'static str, &'static str)],
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationFormMode::new(preview_request_scope(entry_ix), preview_form_schema()),
        "Choose how Luma should connect to this account.",
    );
    let mut form_state = matches!(status, ElicitationStatus::Pending { .. }).then(|| {
        let acp::ElicitationMode::Form(mode) = &request.mode else {
            unreachable!();
        };
        ElicitationFormState::new(&mode.requested_schema, window, cx)
    });
    if let Some(form_state) = &mut form_state {
        for (field_name, error) in field_errors {
            form_state.set_field_error(*field_name, *error);
        }
    }

    render_preview_card(entry_ix, request, status, form_state.as_ref(), cx)
}

fn preview_url() -> &'static str {
    "https://auth.example.com/oauth/authorize?client_id=zed-desktop&redirect_uri=zed%3A%2F%2Fagent%2Facp%2Fcallback&scope=profile%20repository%20terminal&state=9b8b0a873a1e4b57b7f9f7b6d2d3d0f4"
}

fn render_url_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationUrlMode::new(
            preview_request_scope(entry_ix),
            acp::ElicitationId::new(format!("preview-url-{entry_ix}")),
            preview_url(),
        ),
        "Authorize Luma in your browser to finish signing in.",
    );

    render_preview_card(entry_ix, request, status, None, cx)
}

fn render_preview_card(
    entry_ix: usize,
    request: acp::CreateElicitationRequest,
    status: ElicitationStatus,
    form_state: Option<&ElicitationFormState>,
    cx: &App,
) -> AnyElement {
    let elicitation = Elicitation {
        id: ElicitationEntryId(format!("preview-elicitation-{entry_ix}").into()),
        request,
        v1_string_patterns: BTreeMap::new(),
        status,
    };

    div()
        .w_full()
        .max_w(px(640.))
        .child(
            ElicitationCard::new(
                entry_ix,
                &elicitation,
                "Example Agent".into(),
                form_state,
                ElicitationCardHandlers::noop(),
            )
            .render(cx),
        )
        .into_any_element()
}

fn pending_status() -> ElicitationStatus {
    let (respond_tx, _response_rx) = oneshot::channel();
    ElicitationStatus::Pending { respond_tx }
}

fn preview_request_scope(index: usize) -> acp::ElicitationRequestScope {
    acp::ElicitationRequestScope::new(acp::RequestId::Number(index as i64))
}

fn preview_form_schema() -> acp::ElicitationSchema {
    acp::ElicitationSchema::new()
        .property(
            "account_name",
            acp::StringPropertySchema::new()
                .title("Account Name")
                .description("Used to label this connection in the agent panel.")
                .default_value("Work"),
            true,
        )
        .property(
            "environment",
            acp::StringPropertySchema::new()
                .title("Environment")
                .description("Select the environment this credential should target.")
                .one_of(vec![
                    acp::EnumOption::new("production", "Production")
                        .description("Use the live account and production resources."),
                    acp::EnumOption::new("staging", "Staging")
                        .description("Validate changes against staging data first."),
                    acp::EnumOption::new("development", "Development"),
                ])
                .default_value("staging"),
            true,
        )
        .property(
            "scopes",
            acp::MultiSelectPropertySchema::titled(vec![
                acp::EnumOption::new("profile", "Profile")
                    .description("Read account identity and basic profile details."),
                acp::EnumOption::new("repository", "Repository Access")
                    .description("Read and update repositories connected to this account."),
                acp::EnumOption::new("terminal", "Terminal Commands"),
            ])
            .title("Access")
            .description("Choose what the agent can use for this authorization.")
            .min_items(1)
            .default_value(vec!["profile".to_string(), "repository".to_string()]),
            true,
        )
        .property(
            "remember",
            acp::BooleanPropertySchema::new()
                .title("Remember Authorization")
                .description("Store this authorization for future sessions.")
                .default_value(true),
            false,
        )
}

fn single_select_options(schema: &acp::StringPropertySchema) -> Vec<ElicitationOption> {
    if let Some(options) = &schema.one_of {
        return options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect();
    }

    schema
        .enum_values
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|value| ElicitationOption {
            value: value.clone(),
            label: SharedString::from(value.clone()),
            description: None,
        })
        .collect()
}

fn single_select_default_value(
    schema: &acp::StringPropertySchema,
    options: &[ElicitationOption],
) -> Option<String> {
    schema
        .default
        .as_ref()
        .filter(|default| {
            options
                .iter()
                .any(|option| option.value.as_str() == default.as_str())
        })
        .cloned()
}

/// A default with an unknown value or the wrong number of selections doesn't match its schema
/// and is ignored.
fn multi_select_default_value(schema: &acp::MultiSelectPropertySchema) -> Option<Vec<String>> {
    let default = schema.default.as_ref()?;
    let options = multi_select_options(schema);
    let all_offered = default
        .iter()
        .all(|value| options.iter().any(|option| &option.value == value));
    let count = default.len() as u64;
    let count_allowed = schema.min_items.is_none_or(|min_items| count >= min_items)
        && schema.max_items.is_none_or(|max_items| count <= max_items);
    (all_offered && count_allowed).then(|| default.clone())
}

fn multi_select_options(schema: &acp::MultiSelectPropertySchema) -> Vec<ElicitationOption> {
    match &schema.items {
        acp::MultiSelectItems::String(items) => items
            .values
            .iter()
            .map(|value| ElicitationOption {
                value: value.clone(),
                label: SharedString::from(value.clone()),
                description: None,
            })
            .collect(),
        acp::MultiSelectItems::Titled(items) => items
            .options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn validate_number_value(
    title: SharedString,
    schema: &acp::NumberPropertySchema,
    value: &str,
) -> Result<f64, SharedString> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| SharedString::from(format!("{title} must be a number")))?;
    if !parsed.is_finite() {
        return Err(format!("{title} must be a finite number").into());
    }
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title} must be at least {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title} must be at most {maximum}").into());
    }

    Ok(parsed)
}

fn validate_integer_value(
    title: SharedString,
    schema: &acp::IntegerPropertySchema,
    value: &str,
) -> Result<i64, SharedString> {
    let parsed = value
        .parse::<i64>()
        .map_err(|_| SharedString::from(format!("{title} must be an integer")))?;
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title} must be at least {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title} must be at most {maximum}").into());
    }

    Ok(parsed)
}

fn validate_string_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let length = value.chars().count();
    if schema
        .min_length
        .is_some_and(|min_length| length < min_length as usize)
    {
        return Err(format!("{title} is too short").into());
    }
    if schema
        .max_length
        .is_some_and(|max_length| length > max_length as usize)
    {
        return Err(format!("{title} is too long").into());
    }

    validate_string_pattern_and_format(title, schema, v1_pattern, value)
}

fn validate_single_select_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    value: &str,
) -> Result<(), SharedString> {
    let options = single_select_options(schema);
    if options.iter().any(|option| option.value.as_str() == value) {
        Ok(())
    } else {
        Err(format!("{title} must be one of the provided options").into())
    }
}

const MAX_ELICITATION_PATTERN_BYTES: usize = 16 * 1024;
const MAX_ELICITATION_PATTERN_INPUT_BYTES: usize = 1024 * 1024;
const ELICITATION_PATTERN_BACKTRACK_LIMIT: usize = 10_000;
const ELICITATION_PATTERN_COMPILED_SIZE_LIMIT: usize = 1024 * 1024;
const ELICITATION_PATTERN_DFA_SIZE_LIMIT: usize = 1024 * 1024;

fn validate_string_pattern_and_format(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let format = schema.format.as_ref().and_then(string_format_json_name);
    if v1_pattern.is_none() && format.is_none() {
        return Ok(());
    }
    if v1_pattern.is_some_and(|pattern| pattern.len() > MAX_ELICITATION_PATTERN_BYTES) {
        return Err(format!("{title} has an invalid validation pattern").into());
    }
    if v1_pattern.is_some() && value.len() > MAX_ELICITATION_PATTERN_INPUT_BYTES {
        return Err(format!("{title} is too long to validate safely").into());
    }

    let mut validation_schema = serde_json::Map::new();
    validation_schema.insert(
        "type".to_string(),
        serde_json::Value::String("string".into()),
    );
    if let Some(pattern) = v1_pattern {
        validation_schema.insert(
            "pattern".to_string(),
            serde_json::Value::String(pattern.into()),
        );
    }
    if let Some(format) = format {
        validation_schema.insert(
            "format".to_string(),
            serde_json::Value::String(format.into()),
        );
    }

    let validation_schema = serde_json::Value::Object(validation_schema);
    let validator = jsonschema::options()
        .should_validate_formats(true)
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .backtrack_limit(ELICITATION_PATTERN_BACKTRACK_LIMIT)
                .size_limit(ELICITATION_PATTERN_COMPILED_SIZE_LIMIT)
                .dfa_size_limit(ELICITATION_PATTERN_DFA_SIZE_LIMIT),
        )
        .build(&validation_schema)
        .map_err(|_| {
            if v1_pattern.is_some() {
                format!("{title} has an invalid validation pattern")
            } else {
                format!("{title} has an invalid validation format")
            }
        })?;
    let value = serde_json::Value::String(value.to_string());
    if let Err(error) = validator.validate(&value) {
        if matches!(
            error.kind(),
            jsonschema::error::ValidationErrorKind::BacktrackLimitExceeded { .. }
        ) {
            return Err(format!("{title} has a validation pattern that is too complex").into());
        }
    } else {
        return Ok(());
    }

    match (
        v1_pattern.is_some(),
        schema.format.as_ref().and_then(string_format_label),
    ) {
        (true, Some(_)) => Err(format!("{title} does not match the requested constraints").into()),
        (true, None) => Err(format!("{title} does not match the requested pattern").into()),
        (false, Some(format)) => Err(format!("{title} must be {format}").into()),
        (false, None) => Ok(()),
    }
}

fn string_format_json_name(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("email"),
        acp::StringFormat::Uri => Some("uri"),
        acp::StringFormat::Date => Some("date"),
        acp::StringFormat::DateTime => Some("date-time"),
        _ => None,
    }
}

fn string_format_label(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("an email address"),
        acp::StringFormat::Uri => Some("a URI"),
        acp::StringFormat::Date => Some("a date"),
        acp::StringFormat::DateTime => Some("a date and time"),
        _ => None,
    }
}

fn property_title(name: &str, property: &acp::ElicitationPropertySchema) -> SharedString {
    let title = match property {
        acp::ElicitationPropertySchema::String(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Number(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Array(schema) => schema.title.as_deref(),
        _ => None,
    };
    SharedString::from(title.unwrap_or(name).to_string())
}

fn property_description(property: &acp::ElicitationPropertySchema) -> Option<SharedString> {
    match property {
        acp::ElicitationPropertySchema::String(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Number(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Array(schema) => schema.description.clone(),
        _ => None,
    }
    .map(SharedString::from)
}

type RespondHandler = Rc<dyn Fn(ElicitationEntryId, &mut Window, &mut App)>;
type OpenUrlHandler = Rc<dyn Fn(ElicitationEntryId, String, &mut Window, &mut App)>;
type BooleanHandler = Rc<dyn Fn(ElicitationEntryId, String, bool, &mut App)>;
type SelectHandler = Rc<dyn Fn(ElicitationEntryId, String, String, &mut App)>;
type MultiSelectHandler = Rc<dyn Fn(ElicitationEntryId, String, String, bool, &mut App)>;

#[derive(Clone)]
pub(crate) struct ElicitationCardHandlers {
    on_sign_in: Option<RespondHandler>,
    on_submit: RespondHandler,
    on_decline: RespondHandler,
    on_cancel: RespondHandler,
    on_dismiss_url: RespondHandler,
    on_open_url: OpenUrlHandler,
    on_boolean_change: BooleanHandler,
    on_single_select_change: SelectHandler,
    on_multi_select_change: MultiSelectHandler,
    on_custom_answer_change: BooleanHandler,
}

impl ElicitationCardHandlers {
    pub(crate) fn new(
        on_submit: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_decline: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_cancel: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_dismiss_url: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_open_url: impl Fn(ElicitationEntryId, String, &mut Window, &mut App) + 'static,
        on_boolean_change: impl Fn(ElicitationEntryId, String, bool, &mut App) + 'static,
        on_single_select_change: impl Fn(ElicitationEntryId, String, String, &mut App) + 'static,
        on_multi_select_change: impl Fn(ElicitationEntryId, String, String, bool, &mut App) + 'static,
    ) -> Self {
        Self {
            on_sign_in: None,
            on_submit: Rc::new(on_submit),
            on_decline: Rc::new(on_decline),
            on_cancel: Rc::new(on_cancel),
            on_dismiss_url: Rc::new(on_dismiss_url),
            on_open_url: Rc::new(on_open_url),
            on_boolean_change: Rc::new(on_boolean_change),
            on_single_select_change: Rc::new(on_single_select_change),
            on_multi_select_change: Rc::new(on_multi_select_change),
            on_custom_answer_change: Rc::new(|_, _, _, _| {}),
        }
    }

    pub(crate) fn with_sign_in(
        mut self,
        handler: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_sign_in = Some(Rc::new(handler));
        self
    }

    pub(crate) fn with_custom_answer_change(
        mut self,
        handler: impl Fn(ElicitationEntryId, String, bool, &mut App) + 'static,
    ) -> Self {
        self.on_custom_answer_change = Rc::new(handler);
        self
    }

    pub(crate) fn noop() -> Self {
        Self::new(
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _, _| {},
        )
    }
}

pub(crate) fn should_render_elicitation(elicitation: &Elicitation) -> bool {
    matches!(
        (&elicitation.status, &elicitation.request.mode),
        (
            ElicitationStatus::Pending { .. },
            acp::ElicitationMode::Form(_) | acp::ElicitationMode::Url(_)
        ) | (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
    )
}

pub(super) fn is_native_form(elicitation: &Elicitation) -> bool {
    matches!(&elicitation.request.mode, acp::ElicitationMode::Form(mode) if has_flag(&mode.requested_schema.meta, "luma.native"))
}

fn requests_credentials(value: &str) -> bool {
    let folded = value.to_ascii_lowercase();
    let normalized = folded.replace([' ', '-', '_'], "");
    [
        "password",
        "passphrase",
        "apikey",
        "accesstoken",
        "refreshtoken",
        "clientsecret",
        "privatekey",
        "onetimecode",
        "密码",
        "密钥",
        "口令",
        "私钥",
        "验证码",
        "令牌",
    ]
    .iter()
    .any(|term| normalized.contains(term))
        || folded
            .split(|ch: char| !ch.is_alphanumeric())
            .any(|word| matches!(word, "secret" | "otp" | "pin"))
}

pub(super) fn requires_sign_in(elicitation: &Elicitation) -> bool {
    let acp::ElicitationMode::Form(mode) = &elicitation.request.mode else {
        return false;
    };
    let schema = &mode.requested_schema;
    let private_choice = |option: &acp::EnumOption| {
        requests_credentials(&option.title)
            || option
                .description
                .as_deref()
                .is_some_and(requests_credentials)
    };
    requests_credentials(&elicitation.request.message)
        || schema.title.as_deref().is_some_and(requests_credentials)
        || schema
            .description
            .as_deref()
            .is_some_and(requests_credentials)
        || schema.properties.iter().any(|(name, property)| {
            name.eq_ignore_ascii_case("token")
                || requests_credentials(name)
                || requests_credentials(&property_title(name, property))
                || property_description(property)
                    .as_deref()
                    .is_some_and(requests_credentials)
                || match property {
                    acp::ElicitationPropertySchema::String(field) => {
                        matches!(&field.format, Some(acp::StringFormat::Other(format))
                            if format.eq_ignore_ascii_case("token") || requests_credentials(format))
                            || field.one_of.iter().flatten().any(private_choice)
                            || field
                                .enum_values
                                .iter()
                                .flatten()
                                .any(|value| requests_credentials(value))
                    }
                    acp::ElicitationPropertySchema::Array(field) => match &field.items {
                        acp::MultiSelectItems::Titled(items) => {
                            items.options.iter().any(private_choice)
                        }
                        acp::MultiSelectItems::String(items) => {
                            items.values.iter().any(|value| requests_credentials(value))
                        }
                        _ => false,
                    },
                    _ => false,
                }
        })
}

pub(super) fn can_open_url(elicitation: &Elicitation, candidate: &str) -> bool {
    matches!(&elicitation.request.mode, acp::ElicitationMode::Url(mode) if mode.url == candidate)
        && matches!(
            elicitation.status,
            ElicitationStatus::Pending { .. } | ElicitationStatus::Accepted
        )
        && !candidate.contains(char::is_control)
        && url::Url::parse(candidate).is_ok_and(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some()
                && (url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        })
}

pub(super) fn can_submit(elicitation: &Elicitation) -> bool {
    matches!(elicitation.status, ElicitationStatus::Pending { .. })
        && match &elicitation.request.mode {
            acp::ElicitationMode::Form(_) => !requires_sign_in(elicitation),
            acp::ElicitationMode::Url(mode) => can_open_url(elicitation, &mode.url),
            _ => false,
        }
}

// Only labels supplied by the runtime can be retained. Free text and
// custom values leave the view with the pending form.
pub(super) fn answer_summary(
    schema: &acp::ElicitationSchema,
    content: &IndexMap<String, acp::ElicitationContentValue>,
) -> Vec<SharedString> {
    use acp::{ElicitationContentValue as Answer, ElicitationPropertySchema as Property};
    schema
        .properties
        .iter()
        .filter_map(|(name, property)| {
            let public = |option: &ElicitationOption| {
                option.label.len() <= 256 && !requests_credentials(&option.label)
            };
            let label = match (property, content.get(name)?) {
                (Property::String(field), Answer::String(value)) => single_select_options(field)
                    .into_iter()
                    .find(|option| public(option) && &option.value == value)?
                    .label
                    .to_string(),
                (Property::Array(field), Answer::StringArray(values)) => {
                    let labels = multi_select_options(field)
                        .into_iter()
                        .filter(|option| public(option) && values.contains(&option.value))
                        .map(|option| option.label.to_string())
                        .collect::<Vec<_>>();
                    if labels.is_empty() {
                        return None;
                    }
                    labels.join(", ")
                }
                (Property::Boolean(_), Answer::Boolean(value)) => {
                    (if *value { ui::t("Yes") } else { ui::t("No") }).to_owned()
                }
                _ => return None,
            };
            let title = property_title(name, property);
            (!requests_credentials(&title)).then(|| format!("{title} · {label}").into())
        })
        .collect()
}

const MIN_URL_DISPLAY_SEGMENT_CHARS: usize = 16;
const MAX_URL_DISPLAY_SEGMENT_CHARS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
struct UrlHostPresentation {
    host: String,
    suspicious_decoded_host: Option<String>,
}

fn url_host_presentation(url: &str) -> Option<UrlHostPresentation> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?.to_string();
    let (decoded_host, suspicious_characters) = crate::unicode_confusables::scan_host(&host);

    Some(UrlHostPresentation {
        host,
        suspicious_decoded_host: (!suspicious_characters.is_empty()).then_some(decoded_host),
    })
}

fn display_url_segments(url: &str) -> Vec<SharedString> {
    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut segment_chars = 0;
    let mut characters = url.chars().peekable();

    while let Some(character) = characters.next() {
        segment.push(character);
        segment_chars += 1;

        let should_split_at_boundary = segment_chars >= MIN_URL_DISPLAY_SEGMENT_CHARS
            && is_url_display_segment_boundary(character);
        let should_split_at_length = segment_chars >= MAX_URL_DISPLAY_SEGMENT_CHARS;

        if characters.peek().is_some() && (should_split_at_boundary || should_split_at_length) {
            segments.push(std::mem::take(&mut segment).into());
            segment_chars = 0;
        }
    }

    if !segment.is_empty() {
        segments.push(segment.into());
    }

    segments
}

fn is_url_display_segment_boundary(character: char) -> bool {
    matches!(character, '/' | '?' | '&' | '#')
}

pub(crate) struct ElicitationCard<'a> {
    entry_ix: usize,
    elicitation: &'a Elicitation,
    requester_name: SharedString,
    form_state: Option<&'a ElicitationFormState>,
    handlers: ElicitationCardHandlers,
    choices: &'a [SharedString],
}

impl<'a> ElicitationCard<'a> {
    pub(crate) fn new(
        entry_ix: usize,
        elicitation: &'a Elicitation,
        requester_name: SharedString,
        form_state: Option<&'a ElicitationFormState>,
        handlers: ElicitationCardHandlers,
    ) -> Self {
        Self {
            entry_ix,
            elicitation,
            requester_name,
            form_state,
            handlers,
            choices: &[],
        }
    }

    pub(super) fn with_choices(mut self, choices: &'a [SharedString]) -> Self {
        self.choices = choices;
        self
    }

    pub(crate) fn render(self, cx: &App) -> Div {
        let border_color = cx.theme().colors().border.opacity(0.8);
        let tool_name_font_size = rems_from_px(13_f32);
        let is_pending = matches!(&self.elicitation.status, ElicitationStatus::Pending { .. });
        let is_accepted_url = matches!(
            (&self.elicitation.status, &self.elicitation.request.mode),
            (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
        );
        let (status_label, status_icon, status_color) = match &self.elicitation.status {
            ElicitationStatus::Pending { .. } => {
                (ui::t("Waiting for input"), IconName::AgentHand, Color::Info)
            }
            ElicitationStatus::Accepted if is_accepted_url => {
                (ui::t("Waiting for completion"), IconName::Info, Color::Info)
            }
            ElicitationStatus::Accepted => (ui::t("Submitted"), IconName::Check, Color::Success),
            ElicitationStatus::Declined => (ui::t("Declined"), IconName::Close, Color::Muted),
            ElicitationStatus::Canceled => (ui::t("Canceled"), IconName::Circle, Color::Muted),
            ElicitationStatus::Completed => (ui::t("Completed"), IconName::Check, Color::Success),
        };

        let message = &self.elicitation.request.message;
        let private_form = requires_sign_in(self.elicitation);
        let unsafe_url = matches!(&self.elicitation.request.mode,
            acp::ElicitationMode::Url(mode) if !can_open_url(self.elicitation, &mode.url));
        let native = self.form_state.is_some_and(|state| state.native)
            || (!is_pending && is_native_form(self.elicitation));
        let summary = if private_form || unsafe_url {
            None
        } else if native
            && self.requester_name.split(" · ").next() == Some(message.as_str())
            && let acp::ElicitationMode::Form(mode) = &self.elicitation.request.mode
        {
            mode.requested_schema
                .properties
                .iter()
                .next()
                .filter(|_| !is_pending && self.choices.is_empty())
                .map(|(name, property)| property_title(name, property))
        } else {
            Some(message.clone().into())
        };
        let body = v_flex().gap_2().p_3().when_some(summary, |body, summary| {
            body.child(Label::new(summary).weight(gpui::FontWeight::MEDIUM))
        });
        let body = match &self.elicitation.request.mode {
            _ if unsafe_url => body.child(
                Label::new(ui::t(
                    "This address cannot be opened safely. Use the provider’s official client.",
                ))
                .color(Color::Warning),
            ),
            _ if private_form => body
                .debug_selector(|| "blocked-credential-form".into())
                .child(
                    Label::new(ui::t(
                        "Use the provider’s sign-in flow. Never enter credentials in a form.",
                    ))
                    .color(Color::Warning),
                )
                .when_some(
                    self.handlers.on_sign_in.clone().filter(|_| is_pending),
                    |body, sign_in| {
                        let id = self.elicitation.id.clone();
                        body.child(
                            Button::new(("elicitation-sign-in", self.entry_ix), ui::t("Sign In"))
                                .tab_index(0isize)
                                .on_click(move |_, window, cx| sign_in(id.clone(), window, cx)),
                        )
                    },
                ),
            acp::ElicitationMode::Form(mode) if is_pending => {
                body.child(self.render_form(mode, cx))
            }
            acp::ElicitationMode::Form(_)
                if native
                    && matches!(self.elicitation.status, ElicitationStatus::Accepted)
                    && !self.choices.is_empty() =>
            {
                body.child(
                    v_flex()
                        .gap_1()
                        .debug_selector(|| format!("submitted-choices-{}", self.entry_ix))
                        .children(
                            self.choices
                                .iter()
                                .cloned()
                                .map(|choice| Label::new(choice).size(LabelSize::Small)),
                        ),
                )
            }
            acp::ElicitationMode::Url(mode) if is_pending || is_accepted_url => {
                body.child(self.render_url_elicitation(mode))
            }
            _ => body,
        };

        v_flex()
            .key_context("Elicitation")
            .tab_group()
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .when(is_pending || is_accepted_url, |card| {
                let cancel = if is_accepted_url {
                    self.handlers.on_dismiss_url.clone()
                } else {
                    self.handlers.on_cancel.clone()
                };
                let id = self.elicitation.id.clone();
                card.on_action(move |_: &menu::Cancel, window, cx| {
                    cancel(id.clone(), window, cx);
                })
            })
            .mx_5()
            .my_1p5()
            .rounded_xl()
            .bg(cx.theme().colors().elevated_surface_background)
            .border_1()
            .border_color(if is_pending {
                cx.theme().status().info.opacity(0.45)
            } else {
                border_color
            })
            .overflow_hidden()
            .child(
                h_flex()
                    .min_h_9()
                    .px_3()
                    .pt_2()
                    .gap_1()
                    .flex_wrap()
                    .w_full()
                    .justify_between()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .px_1()
                            .child(
                                Icon::new(status_icon)
                                    .size(IconSize::Small)
                                    .color(status_color),
                            )
                            .child(
                                Label::new(
                                    ui::t("Input requested by {agent}")
                                        .replace("{agent}", &self.requester_name),
                                )
                                .size(LabelSize::Custom(tool_name_font_size))
                                .truncate(),
                            ),
                    )
                    .when(!native || !is_pending, |header| {
                        header.child(
                            Label::new(status_label)
                                .size(LabelSize::Small)
                                .color(status_color),
                        )
                    }),
            )
            .child(body)
            .when(is_pending || is_accepted_url, |this| {
                this.child(self.render_actions(!private_form && !unsafe_url, cx))
            })
    }

    fn render_form(&self, mode: &acp::ElicitationFormMode, cx: &App) -> AnyElement {
        let Some(state) = self.form_state else {
            return Empty.into_any_element();
        };

        let required = mode
            .requested_schema
            .required
            .as_deref()
            .unwrap_or_default();
        let count = state.fields.len();
        v_flex()
            .gap_2()
            .when_some(mode.requested_schema.title.clone(), |this, title| {
                this.child(Label::new(title).size(LabelSize::Small))
            })
            .when_some(
                mode.requested_schema.description.clone(),
                |this, description| {
                    this.child(
                        Label::new(description)
                            .size(LabelSize::Small)
                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                    )
                },
            )
            .children(
                mode.requested_schema
                    .properties
                    .iter()
                    .filter_map(|(name, property)| Some((name, property, state.fields.get(name)?)))
                    .enumerate()
                    .map(|(index, (field_name, property, field))| {
                        let is_required = required.contains(field_name);
                        let mut labels = Vec::new();
                        if count > 1 {
                            labels.push(
                                ui::t("Question {index} of {count}")
                                    .replace("{index}", &(index + 1).to_string())
                                    .replace("{count}", &count.to_string()),
                            );
                        }
                        if is_required {
                            labels.push(ui::t("Required").to_owned());
                        }
                        v_flex()
                            .gap_0p5()
                            .debug_selector(|| format!("elicitation-field-{field_name}"))
                            .when(!labels.is_empty(), |row| {
                                row.child(
                                    Label::new(labels.join(" · "))
                                        .size(LabelSize::Small)
                                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                                )
                            })
                            .child(self.render_field(
                                field_name,
                                property,
                                field,
                                is_required,
                                state.field_errors.get(field_name),
                                cx,
                            ))
                    }),
            )
            .into_any_element()
    }

    fn render_field(
        &self,
        field_name: &str,
        property: &acp::ElicitationPropertySchema,
        field: &ElicitationFieldState,
        is_required: bool,
        error: Option<&SharedString>,
        cx: &App,
    ) -> AnyElement {
        let label = property_title(field_name, property);
        let description = property_description(property);
        let label_color = if error.is_some() {
            Color::Error
        } else {
            Color::Default
        };

        if let ElicitationFieldState::Boolean(value) = field {
            if is_required {
                return v_flex()
                    .gap_1()
                    .id(format!("elicitation-bool-{}-{field_name}", self.entry_ix))
                    .role(Role::RadioGroup)
                    .aria_label(label.clone())
                    .child(Label::new(label).size(LabelSize::Small).color(label_color))
                    .when_some(description, |row, description| {
                        row.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(crate::ui::tool_status_color(Color::Muted, cx)),
                        )
                    })
                    .children(
                        [(true, ui::t("Yes")), (false, ui::t("No"))]
                            .into_iter()
                            .map(|(choice, label)| {
                                let name = field_name.to_string();
                                let on_change = self.handlers.on_boolean_change.clone();
                                let id = self.elicitation.id.clone();
                                ChoiceCard::radio(
                                    format!("elicitation-bool-{}-{name}-{choice}", self.entry_ix),
                                    label,
                                    *value == Some(choice),
                                )
                                .invalid(error.is_some())
                                .on_click(move |_, _, cx| {
                                    on_change(id.clone(), name.clone(), choice, cx)
                                })
                            }),
                    )
                    .when_some(error.cloned(), |row, error| {
                        row.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                    })
                    .into_any_element();
            }
            let checkbox_state = if *value == Some(true) {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            };
            let next_value = *value != Some(true);
            let on_boolean_change = self.handlers.on_boolean_change.clone();
            let elicitation_id = self.elicitation.id.clone();
            let field_name = field_name.to_string();
            let row_id = format!("elicitation-bool-row-{}-{field_name}", self.entry_ix);
            let checkbox_id = format!("elicitation-bool-{}-{field_name}", self.entry_ix);

            return v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .id(row_id)
                        .tab_index(0)
                        .w_full()
                        .items_start()
                        .gap_1()
                        .cursor_pointer()
                        .focus_visible(|this| this.bg(cx.theme().colors().element_hover))
                        .on_click(move |_, _window, cx| {
                            on_boolean_change(
                                elicitation_id.clone(),
                                field_name.clone(),
                                next_value,
                                cx,
                            );
                        })
                        .child(div().child(Checkbox::new(checkbox_id, checkbox_state)))
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new(label).size(LabelSize::Small).color(label_color))
                                .when_some(description, |this, description| {
                                    this.child(
                                        Label::new(description)
                                            .size(LabelSize::Small)
                                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                                    )
                                }),
                        ),
                )
                .when_some(error.cloned(), |this, error| {
                    this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                })
                .into_any_element();
        }

        let group_label = label.clone();
        let label = if error.is_some() {
            Label::new(label).size(LabelSize::Small).color(Color::Error)
        } else {
            Label::new(label).size(LabelSize::Small)
        };

        v_flex()
            .gap_1()
            .child(label)
            .when_some(description, |this, description| {
                this.child(
                    Label::new(description)
                        .size(LabelSize::Small)
                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                )
            })
            .child(match field {
                ElicitationFieldState::Text(editor) => {
                    self.render_text_field(editor, error.is_some(), cx)
                }
                ElicitationFieldState::Boolean(_) => Empty.into_any_element(),
                ElicitationFieldState::SingleSelect { value } => {
                    let options = match property {
                        acp::ElicitationPropertySchema::String(schema) => {
                            single_select_options(schema)
                        }
                        _ => Vec::new(),
                    };
                    self.render_single_select(
                        field_name,
                        group_label,
                        value.as_ref(),
                        options,
                        error.is_some(),
                        cx,
                    )
                }
                ElicitationFieldState::MultiSelect(selected) => {
                    let options = match property {
                        acp::ElicitationPropertySchema::Array(schema) => {
                            multi_select_options(schema)
                        }
                        _ => Vec::new(),
                    };
                    v_flex()
                        .id(format!("elicitation-multi-{}-{field_name}", self.entry_ix))
                        .role(Role::Group)
                        .aria_label(group_label)
                        .gap_1()
                        .children(options.into_iter().map(|option| {
                            let is_selected = selected.contains(&option.value);
                            let on_multi_select_change =
                                self.handlers.on_multi_select_change.clone();
                            let elicitation_id = self.elicitation.id.clone();
                            let field_name = field_name.to_string();
                            let card_id = format!(
                                "elicitation-multi-option-{}-{field_name}-{}",
                                self.entry_ix, option.value
                            );
                            let value = option.value;
                            ChoiceCard::checkbox(card_id, option.label, is_selected)
                                .when_some(option.description, |this, description| {
                                    this.description(description)
                                })
                                .invalid(error.is_some())
                                .on_click(move |_, _window, cx| {
                                    on_multi_select_change(
                                        elicitation_id.clone(),
                                        field_name.clone(),
                                        value.clone(),
                                        !is_selected,
                                        cx,
                                    );
                                })
                        }))
                        .children(self.render_custom_answer(field_name, true, error.is_some(), cx))
                        .into_any_element()
                }
            })
            .when_some(error.cloned(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .into_any_element()
    }

    fn render_text_field(&self, editor: &Entity<Editor>, invalid: bool, cx: &App) -> AnyElement {
        let on_submit = self.handlers.on_submit.clone();
        let elicitation_id = self.elicitation.id.clone();
        let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
        let colors = cx.theme().colors();
        div()
            .track_focus(&editor.focus_handle(cx).tab_stop(true))
            .on_action(move |_: &menu::Confirm, window, cx| {
                if !is_submitting {
                    on_submit(elicitation_id.clone(), window, cx);
                }
            })
            .rounded_sm()
            .border_1()
            .border_color(if invalid {
                Color::Error.color(cx)
            } else {
                colors.border.opacity(0.8)
            })
            .focus_visible(|this| this.border_color(colors.border_focused))
            .bg(colors.editor_background)
            .px_1()
            .py_0p5()
            .text_xs()
            .child(editor.clone())
            .into_any_element()
    }

    fn render_custom_answer(
        &self,
        field_name: &str,
        multiple: bool,
        invalid: bool,
        cx: &App,
    ) -> Option<Div> {
        let answer = self.form_state?.custom_answers.get(field_name)?;
        let name = field_name.to_string();
        let id = format!("elicitation-custom-{}-{name}", self.entry_ix);
        let choice = if multiple {
            ChoiceCard::checkbox(id, ui::t("Custom answer"), answer.selected)
        } else {
            ChoiceCard::radio(id, ui::t("Custom answer"), answer.selected)
        };
        let select = self.handlers.on_custom_answer_change.clone();
        let elicitation = self.elicitation.id.clone();
        let selected = !multiple || !answer.selected;
        let focus = answer.editor.focus_handle(cx);
        Some(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .debug_selector(|| format!("elicitation-custom-choice-{field_name}"))
                        .child(choice.invalid(invalid).on_click(move |_, window, cx| {
                            select(elicitation.clone(), name.clone(), selected, cx);
                            if selected {
                                focus.focus(window, cx);
                            }
                        })),
                )
                .when(answer.selected, |row| {
                    row.child(self.render_text_field(&answer.editor, invalid, cx))
                }),
        )
    }

    fn render_single_select(
        &self,
        field_name: &str,
        group_label: SharedString,
        selected_value: Option<&String>,
        options: Vec<ElicitationOption>,
        has_error: bool,
        cx: &App,
    ) -> AnyElement {
        let entry_ix = self.entry_ix;
        let elicitation_id = self.elicitation.id.clone();
        let custom_answer = self.render_custom_answer(field_name, false, has_error, cx);
        let field_name = field_name.to_string();
        let on_single_select_change = self.handlers.on_single_select_change.clone();

        v_flex()
            .id(format!("elicitation-select-{entry_ix}-{field_name}"))
            .role(Role::RadioGroup)
            .aria_label(group_label)
            .gap_1()
            .children(options.into_iter().map(|option| {
                let card_id = format!(
                    "elicitation-select-option-{entry_ix}-{field_name}-{}",
                    option.value
                );
                let is_selected =
                    selected_value.is_some_and(|selected_value| selected_value == &option.value);
                let option_value = option.value;
                let elicitation_id = elicitation_id.clone();
                let field_name = field_name.clone();
                let on_single_select_change = on_single_select_change.clone();

                ChoiceCard::radio(card_id, option.label, is_selected)
                    .when_some(option.description, |this, description| {
                        this.description(description)
                    })
                    .invalid(has_error)
                    .on_click(move |_, _window, cx| {
                        on_single_select_change(
                            elicitation_id.clone(),
                            field_name.clone(),
                            option_value.clone(),
                            cx,
                        );
                    })
            }))
            .children(custom_answer)
            .into_any_element()
    }

    fn render_url_elicitation(&self, mode: &acp::ElicitationUrlMode) -> AnyElement {
        v_flex()
            .gap_2()
            .when_some(url_host_presentation(&mode.url), |this, presentation| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Label::new(ui::t("Destination"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(Label::new(presentation.host).size(LabelSize::Small)),
                        )
                        .when_some(
                            presentation.suspicious_decoded_host,
                            |this, decoded_host| {
                                this.child(
                                    h_flex()
                                        .items_start()
                                        .gap_1()
                                        .child(
                                            Icon::new(IconName::Warning)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                        .child(
                                            Label::new(format!(
                                                "This internationalized address displays as {decoded_host}. Verify it carefully."
                                            ))
                                            .size(LabelSize::Small)
                                            .color(Color::Warning),
                                        ),
                                )
                            },
                        ),
                )
            })
            .child(Self::render_url_summary(&mode.url))
            .into_any_element()
    }

    fn render_url_summary(url: &str) -> AnyElement {
        h_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .items_start()
            .child(
                div().h(rems_from_px(16_f32)).flex().items_center().child(
                    Icon::new(IconName::Link)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(h_flex().min_w_0().flex_1().flex_wrap().children(
                display_url_segments(url).into_iter().map(|segment| {
                    Label::new(segment)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }),
            ))
            .into_any_element()
    }

    fn render_actions(&self, can_accept: bool, cx: &App) -> AnyElement {
        let open_url = match &self.elicitation.request.mode {
            acp::ElicitationMode::Url(mode) => Some(mode.url.clone()),
            _ => None,
        };
        let is_accepted_url =
            open_url.is_some() && matches!(self.elicitation.status, ElicitationStatus::Accepted);
        let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
        let (accept_label, accept_icon, accept_icon_color) = if is_accepted_url {
            (ui::t("Open Again"), IconName::ArrowUpRight, Color::Muted)
        } else if open_url.is_some() {
            (ui::t("Open"), IconName::ArrowUpRight, Color::Muted)
        } else {
            (ui::t("Submit"), IconName::Check, Color::Success)
        };
        let border_color = cx.theme().colors().border.opacity(0.8);
        let on_submit = self.handlers.on_submit.clone();
        let on_open_url = self.handlers.on_open_url.clone();
        let on_decline = self.handlers.on_decline.clone();
        let on_cancel = self.handlers.on_cancel.clone();
        let on_dismiss_url = self.handlers.on_dismiss_url.clone();
        let submit_id = self.elicitation.id.clone();
        let decline_id = self.elicitation.id.clone();
        let cancel_id = self.elicitation.id.clone();
        let dismiss_id = self.elicitation.id.clone();

        h_flex()
            .w_full()
            .p_2()
            .flex_wrap()
            .gap_1()
            .justify_end()
            .border_t_1()
            .border_color(border_color)
            .when(can_accept, |row| {
                row.child(
                    Button::new(("elicitation-accept", self.entry_ix), accept_label)
                        .style(ButtonStyle::OutlinedCustom(
                            cx.theme().colors().border_focused,
                        ))
                        .tab_index(0_isize)
                        .size(ButtonSize::Medium)
                        .start_icon(
                            Icon::new(accept_icon)
                                .size(IconSize::Small)
                                .color(accept_icon_color),
                        )
                        .label_size(LabelSize::Small)
                        .disabled(is_submitting)
                        .on_click(move |_, window, cx| {
                            if let Some(url) = &open_url {
                                on_open_url(submit_id.clone(), url.clone(), window, cx);
                                if !is_accepted_url {
                                    on_submit(submit_id.clone(), window, cx);
                                }
                            } else {
                                on_submit(submit_id.clone(), window, cx);
                            }
                        }),
                )
            })
            .when(!is_accepted_url, |this| {
                this.child(
                    Button::new(("elicitation-decline", self.entry_ix), ui::t("Decline"))
                        .tab_index(0_isize)
                        .size(ButtonSize::Medium)
                        .start_icon(
                            Icon::new(IconName::Close)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_decline(decline_id.clone(), window, cx);
                        }),
                )
                .child(
                    Button::new(("elicitation-cancel", self.entry_ix), ui::t("Cancel"))
                        .tab_index(0_isize)
                        .size(ButtonSize::Medium)
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_cancel(cancel_id.clone(), window, cx);
                        }),
                )
            })
            .when(is_accepted_url, |this| {
                this.child(
                    Button::new(("elicitation-dismiss-url", self.entry_ix), ui::t("Cancel"))
                        .tab_index(0_isize)
                        .size(ButtonSize::Medium)
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_dismiss_url(dismiss_id.clone(), window, cx);
                        }),
                )
            })
            .into_any_element()
    }
}
