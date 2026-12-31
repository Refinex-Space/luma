use super::*;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn map_fields_validate_names_values_and_duplicates() {
    assert!(validate_key(Kind::Variable, "A=B", None, &[]).is_err());
    assert!(validate_key(Kind::Variable, "A\nB", None, &[]).is_err());
    assert!(validate_key(Kind::Action, "source.fixAll", None, &[]).is_ok());
    assert!(validate_key(Kind::Feature, "liga", None, &[]).is_ok());
    assert!(validate_key(Kind::Feature, "bad!", None, &[]).is_err());
    assert!(validate_key(Kind::Digraph, ":)", None, &[]).is_ok());
    assert!(validate_key(Kind::Digraph, "字😀", None, &[]).is_ok());
    assert!(validate_key(Kind::Digraph, "abc", None, &[]).is_err());
    for reserved in ["allowed", "parser", "plugins"] {
        assert!(validate_key(Kind::Option, reserved, None, &[]).is_err());
    }
    assert!(validate_key(Kind::Option, "printWidth", None, &[]).is_ok());
    let rows = vec![("liga".to_owned(), json!(1))];
    assert!(validate_key(Kind::Feature, "liga", None, &rows).is_err());
    assert!(validate_key(Kind::Feature, "liga", Some("liga"), &rows).is_ok());
    assert!(number(Kind::Feature, "4294967296").is_err());
    assert!(number(Kind::Feature, "-1").is_err());
    assert_eq!(number(Kind::Feature, "0").expect("off"), json!(0));
    assert_eq!(number(Kind::Option, "-3.5").expect("decimal"), json!(-3.5));
    assert!(number(Kind::Option, "NaN").is_err());
    assert!(number(Kind::Option, "true").is_err());
}

#[test]
fn map_fields_patterns_keep_globs_with_commas_and_whitespace() {
    let patterns = vec!["*.{js,jsx}".to_owned(), "some file.txt".to_owned()];
    let value = pattern_values(patterns.clone()).expect("valid patterns");
    assert_eq!(value, json!(patterns));
    assert!(pattern_values(vec!["[".into()]).is_err());
    assert!(pattern_values(vec!["*.js".into(), "*.js".into()]).is_err());
    assert!(pattern_values(vec![String::new()]).is_err());
    let mut files = settings::FileTypeMap::default();
    Edit::put(None, "JavaScript", Some(value))
        .apply(&mut files)
        .expect("patterns");
    assert_eq!(files.rows(), vec![("JavaScript".into(), json!(patterns))]);
}

#[test]
fn map_fields_preserve_unrelated_nested_values_and_scalar_types() {
    let nested = json!([{"files": ["a,b.*", "*.tsx"], "options": {"unknown": null}}]);
    let mut options = SettingsMap::<String, Value>::default();
    options.insert("overrides".into(), nested.clone());
    for (key, value) in [
        ("useTabs", json!(false)),
        ("width", json!(80)),
        ("style", json!("false")),
        ("empty", Value::Null),
    ] {
        Edit::put(None, key, Some(value.clone()))
            .apply(&mut options)
            .expect("insert");
        assert_eq!(options.get(key), Some(&value));
    }
    Edit::put(Some("width"), "printWidth", Some(json!(120)))
        .apply(&mut options)
        .expect("rename");
    assert!(
        Edit::put(Some("style"), "useTabs", Some(json!(true)))
            .apply(&mut options)
            .is_err()
    );
    assert!(Edit::Remove("missing".into()).apply(&mut options).is_err());
    assert_eq!(options.get("overrides"), Some(&nested));
    assert_eq!(options.get("style"), Some(&json!("false")));
    assert!(!options.contains_key("width"));
}

#[test]
fn map_fields_hidden_values_never_populate_visible_rows() {
    let mut variables = SettingsMap::<String, String>::default();
    variables.insert("FIRST".into(), "fixture-one".into());
    variables.insert("SECOND".into(), "fixture-two".into());
    assert!(variables.rows().iter().all(|(_, value)| value.is_null()));
    Edit::put(Some("FIRST"), "RENAMED", None)
        .apply(&mut variables)
        .expect("keep existing value");
    assert!(
        variables
            .get("RENAMED")
            .is_some_and(|value| value == "fixture-one")
    );
    Edit::put(Some("RENAMED"), "RENAMED", Some(json!("")))
        .apply(&mut variables)
        .expect("intentional empty");
    assert!(variables.get("RENAMED").is_some_and(String::is_empty));
    assert!(
        variables
            .get("SECOND")
            .is_some_and(|value| value == "fixture-two")
    );
    assert!(variables.rows().iter().all(|(_, value)| value.is_null()));
}

fn field<T: MapField>(settings: &SettingsWindow, path: &str) -> SettingField<T> {
    settings
        .pages
        .iter()
        .flat_map(|page| page.items.iter())
        .find_map(|item| {
            let SettingsPageItem::SettingItem(item) = item else {
                return None;
            };
            (item.field.json_path() == Some(path))
                .then(|| {
                    item.field
                        .as_any()
                        .downcast_ref::<SettingField<T>>()
                        .copied()
                })
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing typed field {path}"))
}

fn settle(view: &mut VisualTestContext) {
    view.run_until_parked();
    for _ in 0..3 {
        view.update(|window, cx| window.simulate_next_frame(cx));
        view.run_until_parked();
    }
}

async fn settings_window(
    cx: &mut TestAppContext,
) -> (WindowHandle<SettingsWindow>, VisualTestContext) {
    settings_window_with_activation(true, cx).await
}

async fn settings_window_with_activation(
    activate: bool,
    cx: &mut TestAppContext,
) -> (WindowHandle<SettingsWindow>, VisualTestContext) {
    let (source, _) = crate::test::keymap_settings_source(cx).await;
    cx.update(|cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("platform keymap");
        cx.bind_keys(bindings);
    });
    let preferences = cx.add_window(|window, cx| {
        if activate {
            window.activate_window();
        }
        SettingsWindow::new(Some(source), window, cx)
    });
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    view.simulate_resize(gpui::size(px(626.), px(680.)));
    settle(&mut view);
    (preferences, view)
}

#[gpui::test]
async fn map_fields_register_all_paths_and_pin_language_and_scope(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    let variables = preferences
        .update(&mut view, |settings, _, cx| {
            field::<settings::FontFeaturesContent>(settings, "buffer_font_features");
            field::<settings::FontFeaturesContent>(settings, "ui_font_features");
            field::<settings::FontFeaturesContent>(settings, "terminal.font_features");
            field::<settings::FileTypeMap>(settings, "file_types");
            field::<SettingsMap<String, Arc<str>>>(settings, "vim.custom_digraphs");
            field::<SettingsMap<String, bool>>(
                settings,
                "languages.$(language).code_actions_on_format",
            );
            field::<SettingsMap<String, Value>>(settings, "languages.$(language).prettier.options");
            field::<SettingsMap<String, String>>(settings, "terminal.env");
            settings.stage(
                SettingsUiFile::User,
                |content, _| {
                    content
                        .project
                        .all_languages
                        .defaults
                        .tasks
                        .get_or_insert_default()
                        .variables = Some(
                        [("INHERITED".to_owned(), "synthetic-value".to_owned())]
                            .into_iter()
                            .collect(),
                    );
                },
                cx,
            );
            field::<SettingsMap<String, String>>(settings, "languages.$(language).tasks.variables")
        })
        .expect("metadata");
    preferences
        .update(&mut view, |owner, _, _| {
            owner.sub_page_stack.push(SubPage::new(
                SubPageLink {
                    title: "Rust".into(),
                    r#type: SubPageType::Language,
                    description: None,
                    search_aliases: &[],
                    json_path: Some("languages.Rust"),
                    in_json: true,
                    files: USER | PROJECT,
                    render: |_, _, _, _| div().into_any_element(),
                },
                "Languages".into(),
            ));
        })
        .expect("Rust language page");
    let write = view.update(|window, cx| {
        let owner = window
            .root::<SettingsWindow>()
            .flatten()
            .expect("settings owner");
        with_language(Some("Rust".into()), || {
            writer(
                variables,
                SettingsUiFile::User,
                capture_language(),
                &owner,
                cx,
            )
        })
    });
    view.update(|window, cx| {
        with_language(Some("Java".into()), || {
            write(
                Edit::put(None, "LOCAL", Some(json!("synthetic-local"))),
                window,
                cx,
            )
            .expect("stage Rust variable");
        })
    });
    settle(&mut view);
    preferences
        .read_with(&view, |settings, cx| {
            let user = settings
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("staged user settings");
            let all = &user.project.all_languages;
            let local = all
                .languages
                .0
                .get("Rust")
                .and_then(|language| language.tasks.as_ref())
                .and_then(|tasks| tasks.variables.as_ref())
                .expect("Rust variables");
            assert!(local.contains_key("LOCAL") && !local.contains_key("INHERITED"));
            assert!(!all.languages.0.contains_key("Java"));
            assert!(
                all.defaults
                    .tasks
                    .as_ref()
                    .and_then(|tasks| tasks.variables.as_ref())
                    .is_some_and(|variables| variables.contains_key("INHERITED"))
            );
            let project =
                SettingsUiFile::Project((WorktreeId::from_usize(1), RelPath::empty_arc()));
            assert!(local_rows(&settings.changes, variables, &project, None, cx).is_empty());
        })
        .expect("scope isolation");
    preferences
        .update(&mut view, |owner, _, _| owner.sub_page_stack.clear())
        .expect("leave Rust settings");
    view.update(|window, cx| {
        assert!(write(Edit::put(None, "LATE", Some(json!("fixture"))), window, cx).is_err());
    });
}

#[gpui::test]
async fn map_fields_quality_uses_native_registered_maps(cx: &mut TestAppContext) {
    let (preferences, view) = settings_window(cx).await;
    preferences
        .read_with(&view, |settings, cx| {
            let registered = cx.global::<SettingFieldRenderer>().renderers.borrow();
            for (path, kind) in [
                (
                    "code_quality.languages",
                    TypeId::of::<BTreeMap<String, bool>>(),
                ),
                (
                    "code_quality.rules",
                    TypeId::of::<BTreeMap<String, settings::CodeQualityRule>>(),
                ),
            ] {
                let actual = settings
                    .pages
                    .iter()
                    .flat_map(|page| page.items.iter())
                    .find_map(|item| {
                        let SettingsPageItem::SettingItem(item) = item else {
                            return None;
                        };
                        (item.field.json_path() == Some(path)).then_some(item)
                    })
                    .expect("quality field");
                assert_eq!(
                    AnySettingField::type_id(actual.field.as_ref()),
                    kind,
                    "{path}"
                );
                assert!(actual.files.contains(USER | PROJECT));
                assert!(
                    registered.contains_key(&kind),
                    "missing renderer for {path}"
                );
            }
        })
        .expect("settings");
}

#[test]
fn map_fields_quality_rejects_duplicate_parameters_and_keeps_sibling_rules() {
    for invalid in [".java", "JAVA", "a/b", "js ts"] {
        assert!(validate_key(Kind::Language, invalid, None, &[]).is_err());
    }
    for invalid in ["python", ":S1", "python:", "rule key:abc"] {
        assert!(validate_key(Kind::Rule, invalid, None, &[]).is_err());
    }
    let mut languages = BTreeMap::<String, bool>::default();
    Edit::put(None, "jsx", Some(json!(false)))
        .apply(&mut languages)
        .expect("language");
    assert_eq!(languages.get("jsx"), Some(&false));
    assert!(
        rule_value(
            None,
            [("limit".into(), "1".into()), ("limit".into(), "2".into())]
        )
        .is_err()
    );
    assert!(rule_value(Some(true), [(String::new(), "2".into())]).is_err());
    let mut rules = BTreeMap::<String, settings::CodeQualityRule>::default();
    Edit::put(None, "java:S1", Some(json!({"enabled":false})))
        .apply(&mut rules)
        .expect("other rule");
    for enabled in [Some(true), None, Some(false)] {
        let value = rule_value(
            enabled,
            [
                ("limit".into(), "  002 ".into()),
                ("legalTrailingCommentPattern".into(), r"^#\s*noqa".into()),
            ],
        )
        .expect("parameters");
        let previous = rules.contains_key("python:S139").then_some("python:S139");
        Edit::put(previous, "python:S139", Some(value))
            .apply(&mut rules)
            .expect("rule override");
        let rule = rules.get("python:S139").expect("updated rule");
        assert_eq!(rule.enabled, enabled);
        let parameters = rule.parameters.as_ref().expect("parameters");
        assert_eq!(parameters.get("limit").map(String::as_str), Some("  002 "));
        assert_eq!(
            parameters
                .get("legalTrailingCommentPattern")
                .map(String::as_str),
            Some(r"^#\s*noqa")
        );
        assert_eq!(
            rules.get("java:S1").expect("unrelated rule").enabled,
            Some(false)
        );
    }
}

#[gpui::test]
async fn map_fields_narrow_terminal_uses_masked_keyboard_input_and_stages_without_writing(
    cx: &mut TestAppContext,
) {
    check_masked_input(true, cx).await;
}

#[gpui::test]
async fn map_fields_inactive_popup_tabs_to_masked_value_and_restores_focus(
    cx: &mut TestAppContext,
) {
    check_masked_input(false, cx).await;
}

async fn check_masked_input(activate: bool, cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window_with_activation(activate, cx).await;
    let masked = Rc::new(RefCell::new(None));
    let _watch = cx.update({
        let masked = masked.clone();
        move |cx| {
            cx.observe_new(move |input: &mut VariableInput, _, cx| {
                masked.replace(Some(input.focus_handle(cx)));
            })
        }
    });
    view.simulate_accessibility_activation();
    let fs = cx.read(|cx| <dyn fs::Fs>::global(cx).as_fake());
    let before = fs.write_count_for_path(paths::settings_file());
    view.simulate_input("#terminal.env");
    settle(&mut view);
    let previous = view.update(|window, cx| window.focused(cx).expect("search focus"));
    let open = |view: &mut VisualTestContext| {
        let trigger = view
            .debug_bounds("settings-map-terminal.env")
            .expect("terminal environment");
        view.simulate_click(trigger.center(), gpui::Modifiers::none());
        settle(view);
        let panel = view
            .debug_bounds("settings-map-editor")
            .expect("map editor");
        assert!(panel.left() >= px(0.) && panel.right() <= px(626.));
        view.simulate_input("DEMO");
        view.simulate_keystrokes("tab");
        settle(view);
        view.update(|window, _| {
            assert_eq!(window.is_window_active(), activate);
            assert!(
                masked
                    .borrow()
                    .as_ref()
                    .expect("masked value")
                    .is_focused(window)
            );
        });
    };
    open(&mut view);
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    view.update(|window, _| assert!(previous.is_focused(window)));
    assert!(
        !preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("clean")
    );
    open(&mut view);
    view.simulate_input("synthetic-input");
    settle(&mut view);
    view.update(|window, cx| {
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        assert!(!tree.contains("synthetic-input"));
        cx.write_to_clipboard(ClipboardItem::new_string("unchanged".to_owned()));
    });
    view.dispatch_action(editor::actions::SelectAll);
    view.dispatch_action(editor::actions::Copy);
    view.dispatch_action(editor::actions::Cut);
    assert!(
        view.read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|text| text == "unchanged")
    );
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    view.update(|window, _| {
        assert_eq!(window.is_window_active(), activate);
        assert!(previous.is_focused(window));
    });
    preferences
        .read_with(&view, |settings, cx| {
            let content = settings
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("staged settings");
            let env = field::<SettingsMap<String, String>>(settings, "terminal.env");
            let variables = (env.pick)(content).expect("terminal variables");
            assert!(
                variables
                    .get("DEMO")
                    .is_some_and(|value| value == "synthetic-input")
            );
        })
        .expect("draft");
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
}

fn click(view: &mut VisualTestContext, selector: &'static str) {
    let bounds = view.debug_bounds(selector).expect(selector);
    view.simulate_click(
        gpui::point(bounds.left() + px(12.), bounds.center().y),
        gpui::Modifiers::none(),
    );
    settle(view);
}

fn staged_rules(
    preferences: WindowHandle<SettingsWindow>,
    view: &VisualTestContext,
) -> BTreeMap<String, settings::CodeQualityRule> {
    preferences
        .read_with(view, |settings, cx| {
            let content = settings
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("draft");
            let rules = field::<BTreeMap<String, settings::CodeQualityRule>>(
                settings,
                "code_quality.rules",
            );
            (rules.pick)(content).expect("staged rules").clone()
        })
        .expect("settings window")
}

#[gpui::test]
async fn map_fields_inactive_popup_accepts_rule_name_on_first_input(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window_with_activation(false, cx).await;
    view.simulate_input("#code_quality.rules");
    settle(&mut view);
    let previous = view.update(|window, cx| window.focused(cx).expect("search focus"));
    click(&mut view, "settings-map-code_quality.rules");
    view.update(|window, _| assert!(!window.is_window_active()));
    view.simulate_input("java:S106");
    click(&mut view, "settings-map-choice-1");
    click(&mut view, "settings-map-name");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    view.update(|window, _| {
        assert!(!window.is_window_active());
        assert!(previous.is_focused(window));
    });
    assert_eq!(
        staged_rules(preferences, &view)
            .get("java:S106")
            .and_then(|rule| rule.enabled),
        Some(true)
    );
}

#[gpui::test]
async fn map_fields_quality_new_rule_defaults_to_enabled(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    view.simulate_input("#code_quality.rules");
    settle(&mut view);
    click(&mut view, "settings-map-code_quality.rules");
    view.simulate_input("java:S106");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    assert_eq!(
        staged_rules(preferences, &view)
            .get("java:S106")
            .and_then(|rule| rule.enabled),
        Some(true)
    );
}

#[gpui::test]
async fn map_fields_quality_new_inherit_needs_parameters(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    view.simulate_input("#code_quality.rules");
    settle(&mut view);
    click(&mut view, "settings-map-code_quality.rules");
    view.simulate_input("java:S106");
    click(&mut view, "settings-map-choice-0");
    click(&mut view, "settings-map-name");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-error").is_some());
    assert!(
        !preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("clean")
    );
    click(&mut view, "settings-map-add-detail");
    view.simulate_input("limit");
    view.simulate_keystrokes("tab");
    settle(&mut view);
    view.simulate_input("10");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    let rules = staged_rules(preferences, &view);
    let rule = rules.get("java:S106").expect("new rule");
    assert_eq!(rule.enabled, None);
    assert_eq!(
        rule.parameters
            .as_ref()
            .and_then(|parameters| parameters.get("limit"))
            .map(String::as_str),
        Some("10")
    );
}

#[gpui::test]
async fn map_fields_quality_inherit_clears_only_the_existing_override(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    let fixture = json!({"code_quality":{"rules":{
        "java:S106":{"enabled":false},
        "python:S139":{"parameters":{"legalTrailingCommentPattern":"pattern"}}
    }}});
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_user_settings(&fixture.to_string(), cx)
            .expect("synthetic rules");
    });
    view.simulate_input("#code_quality.rules");
    settle(&mut view);
    for clear_override in [true, false] {
        click(&mut view, "settings-map-code_quality.rules");
        view.simulate_keystrokes("enter");
        settle(&mut view);
        if clear_override {
            click(&mut view, "settings-map-choice-0");
            click(&mut view, "settings-map-name");
        }
        view.simulate_keystrokes("enter");
        settle(&mut view);
        assert!(view.debug_bounds("settings-map-editor").is_none());
        let rules = staged_rules(preferences, &view);
        assert!(!rules.contains_key("java:S106"));
        let inherited = rules.get("python:S139").expect("inherited rule");
        assert_eq!(inherited.enabled, None);
        assert_eq!(
            inherited
                .parameters
                .as_ref()
                .and_then(|parameters| parameters.get("legalTrailingCommentPattern"))
                .map(String::as_str),
            Some("pattern")
        );
    }
}

#[gpui::test]
async fn map_fields_quality_form_keeps_errors_and_cancels_uncommitted_edits(
    cx: &mut TestAppContext,
) {
    let (preferences, mut view) = settings_window(cx).await;
    let popup = Rc::new(RefCell::new(None));
    let _watch = cx.update({
        let popup = popup.clone();
        move |cx| {
            cx.observe_new(move |_: &mut MapEditor, _, cx| {
                popup.replace(Some(cx.weak_entity()));
            })
        }
    });
    view.simulate_input("#code_quality.rules");
    settle(&mut view);
    click(&mut view, "settings-map-code_quality.rules");
    let editor = popup
        .borrow()
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .expect("map editor");
    view.simulate_input("python:S139");
    click(&mut view, "settings-map-choice-1");
    for (index, value) in ["first", "second"].into_iter().enumerate() {
        click(&mut view, "settings-map-add-detail");
        let (name, content) = editor.read_with(&view, |editor, cx| {
            let form = editor.form.as_ref().expect("rule form");
            assert_eq!(form.key.read(cx).text(cx), "python:S139");
            let Control::Rule {
                enabled,
                parameters,
            } = &form.value
            else {
                panic!("rule control")
            };
            assert_eq!(*enabled, Some(true));
            assert_eq!(parameters.len(), index + 1, "one new parameter");
            parameters.last().expect("new parameter").clone()
        });
        view.update(|window, cx| {
            assert!(
                name.focus_handle(cx).is_focused(window),
                "new parameter name must have focus"
            )
        });
        view.simulate_input("legalTrailingCommentPattern");
        view.simulate_keystrokes("tab");
        settle(&mut view);
        view.update(|window, cx| {
            assert!(
                content.focus_handle(cx).is_focused(window),
                "Tab must reach the new parameter value"
            )
        });
        view.simulate_input(value);
        settle(&mut view);
        assert_eq!(
            name.read_with(&view, |input, cx| input.text(cx)),
            "legalTrailingCommentPattern"
        );
        assert_eq!(content.read_with(&view, |input, cx| input.text(cx)), value);
    }
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(
        editor.read_with(&view, |editor, _| editor.error.is_some()),
        "duplicate was not rejected"
    );
    assert!(view.debug_bounds("settings-map-error").is_some());
    assert!(
        !preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("clean")
    );
    click(&mut view, "settings-map-remove-detail-1");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    let check_draft = |view: &VisualTestContext| {
        preferences
            .read_with(view, |settings, cx| {
                let rule = settings
                    .changes
                    .content(&SettingsUiFile::User, cx)
                    .and_then(|settings| {
                        settings
                            .project
                            .code_quality
                            .as_ref()?
                            .rules
                            .as_ref()?
                            .get("python:S139")
                    })
                    .expect("one staged rule");
                assert_eq!(rule.enabled, Some(true));
                assert_eq!(
                    rule.parameters
                        .as_ref()
                        .and_then(|parameters| parameters.get("legalTrailingCommentPattern"))
                        .map(String::as_str),
                    Some("first")
                );
            })
            .expect("draft");
    };
    check_draft(&view);
    click(&mut view, "settings-map-code_quality.rules");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    click(&mut view, "settings-map-choice-2");
    view.simulate_keystrokes("escape escape");
    settle(&mut view);
    assert!(view.debug_bounds("settings-map-editor").is_none());
    check_draft(&view);
}

#[gpui::test]
async fn map_fields_inactive_row_and_inherited_preview_are_not_local(cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    let env = preferences
        .update(&mut view, |settings, _, cx| {
            let field = field::<SettingsMap<String, String>>(settings, "terminal.env");
            settings.stage(
                SettingsUiFile::User,
                |content, app| {
                    (field.write)(
                        content,
                        Some(
                            [("OTHER".into(), "synthetic-private".into())]
                                .into_iter()
                                .collect(),
                        ),
                        app,
                    );
                },
                cx,
            );
            settings.stage(
                preview.clone(),
                |content, _| content.vim_mode = Some(false),
                cx,
            );
            assert!(
                local_rows(&settings.changes, field, &preview, None, cx).is_empty(),
                "preview displayed inherited entries as editable"
            );
            field
        })
        .expect("settings");
    let callback = view.update(|window, cx| {
        let owner = window
            .root::<SettingsWindow>()
            .flatten()
            .expect("settings owner");
        let remove = writer(env, SettingsUiFile::User, None, &owner, cx);
        assert!(remove(Edit::Remove("removed-after-opening".into()), window, cx).is_err());
        remove
    });
    let other = cx.add_window(|window, cx| SettingsWindow::new(None, window, cx));
    let mut other_view = VisualTestContext::from_window(other.into(), cx);
    other_view.update(|window, cx| {
        assert!(
            callback(
                Edit::put(None, "OTHER_WINDOW", Some(json!("synthetic"))),
                window,
                cx
            )
            .is_err()
        );
    });
    assert!(
        !other
            .read_with(&other_view, |owner, _| owner.changes.dirty())
            .expect("unrelated window")
    );
}

#[derive(Clone, Copy, PartialEq)]
enum MapChange {
    Existing,
    UnderDraft,
    NewKey,
    OtherKey,
    RemoveTwo,
    Masked,
}

async fn check_open_map(change: MapChange, cx: &mut TestAppContext) {
    let (preferences, mut view) = settings_window(cx).await;
    let load = |changed: bool, cx: &mut TestAppContext| {
        let mut features = json!({"calt": 1, "liga": 1, "zero": 0});
        if changed {
            match change {
                MapChange::Existing | MapChange::UnderDraft => features["calt"] = json!(3),
                MapChange::OtherKey => features["liga"] = json!(3),
                MapChange::NewKey => features["ss01"] = json!(3),
                _ => {}
            }
        }
        let fixture = json!({
            "buffer_font_features": features,
            "terminal": {"env":{"DEMO": if changed {"fixture-second"} else {"fixture-first"}}}
        });
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&fixture.to_string(), cx)
                .expect("synthetic settings");
        });
    };
    load(false, cx);
    if change == MapChange::UnderDraft {
        preferences
            .update(&mut view, |owner, _, cx| {
                let features =
                    field::<settings::FontFeaturesContent>(owner, "buffer_font_features");
                owner.stage(
                    SettingsUiFile::User,
                    |content, app| {
                        let mut current = (features.pick)(content).expect("local features").clone();
                        current.0.insert("calt".into(), 2);
                        (features.write)(content, Some(current), app);
                    },
                    cx,
                );
            })
            .expect("draft");
    }
    let popup = Rc::new(RefCell::new(None));
    let _watch = cx.update({
        let popup = popup.clone();
        move |cx| {
            cx.observe_new(move |_: &mut MapEditor, _, cx| {
                popup.replace(Some(cx.weak_entity()));
            })
        }
    });
    let path = if change == MapChange::Masked {
        "terminal.env"
    } else {
        "buffer_font_features"
    };
    view.simulate_accessibility_activation();
    view.simulate_input(&format!("#{path}"));
    settle(&mut view);
    let trigger = view
        .debug_bounds(if change == MapChange::Masked {
            "settings-map-terminal.env"
        } else {
            "settings-map-buffer_font_features"
        })
        .expect("map trigger");
    view.simulate_click(trigger.center(), gpui::Modifiers::none());
    settle(&mut view);
    let editor = popup
        .borrow()
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .expect("open list");
    editor.update_in(&mut view, |panel, window, cx| {
        if change == MapChange::RemoveTwo {
            panel.remove(0, window, cx);
            assert!(panel.error.is_none());
            panel.remove(0, window, cx);
            assert!(panel.error.is_none());
            return;
        }
        panel.open((change != MapChange::NewKey).then_some(0), window, cx);
        let form = panel.form.as_ref().expect("edit selected entry");
        if change == MapChange::Masked {
            assert!(matches!(form.value, Control::Variable(None)));
            assert!(panel.rows.iter().all(|(_, value)| value.is_null()));
            form.key
                .update(cx, |input, cx| input.set_text("RENAMED", window, cx));
        } else {
            if change == MapChange::NewKey {
                form.key
                    .update(cx, |input, cx| input.set_text("ss01", window, cx));
            } else {
                assert_eq!(form.previous.as_deref(), Some("calt"));
            }
            let Control::Number(number) = &form.value else {
                panic!("feature value")
            };
            number.update(cx, |input, cx| input.set_text("4", window, cx));
        }
    });
    if change != MapChange::RemoveTwo {
        load(true, cx);
        settle(&mut view);
        view.simulate_keystrokes("enter");
    }
    settle(&mut view);
    let conflict = !matches!(change, MapChange::OtherKey | MapChange::RemoveTwo);
    if conflict {
        editor.read_with(&view, |panel, cx| {
            assert_eq!(
                panel.error,
                Some(ui::t("Settings changed. Reopen this list."))
            );
            let form = panel.form.as_ref().expect("input retained");
            if let Control::Number(number) = &form.value {
                assert_eq!(number.read(cx).text(cx), "4");
            }
        });
        assert!(view.debug_bounds("settings-map-error").is_some());
        assert!(view.debug_bounds("settings-map-editor").is_some());
    }
    if change == MapChange::Masked {
        view.update(|window, _| {
            let tree = window.debug_a11y_tree_json().expect("accessibility tree");
            assert!(!tree.contains("fixture-first") && !tree.contains("fixture-second"));
        });
    }
    preferences
        .read_with(&view, |owner, cx| {
            let user = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("user content");
            let features = field::<settings::FontFeaturesContent>(owner, "buffer_font_features");
            let features = &(features.pick)(user).expect("features").0;
            match change {
                MapChange::Existing => assert_eq!(features.get("calt"), Some(&3)),
                MapChange::UnderDraft => assert_eq!(features.get("calt"), Some(&2)),
                MapChange::NewKey => assert_eq!(features.get("ss01"), Some(&3)),
                MapChange::OtherKey => {
                    assert_eq!(features.get("calt"), Some(&4));
                    assert_eq!(features.get("liga"), Some(&3));
                }
                MapChange::RemoveTwo => {
                    assert_eq!(features.len(), 1);
                    assert_eq!(features.get("zero"), Some(&0));
                }
                MapChange::Masked => {
                    let env = field::<SettingsMap<String, String>>(owner, "terminal.env");
                    let local = (env.pick)(user).expect("environment");
                    assert!(!local.contains_key("RENAMED"));
                    assert!(
                        local
                            .get("DEMO")
                            .is_some_and(|value| value == "fixture-second")
                    );
                }
            }
            assert_eq!(
                owner.changes.dirty(),
                !conflict || change == MapChange::UnderDraft
            );
        })
        .expect("latest state");
}

#[gpui::test]
async fn map_fields_open_map_rejects_changed_entry(cx: &mut TestAppContext) {
    check_open_map(MapChange::Existing, cx).await;
}
#[gpui::test]
async fn map_fields_open_map_checks_external_changes_under_draft(cx: &mut TestAppContext) {
    check_open_map(MapChange::UnderDraft, cx).await;
}
#[gpui::test]
async fn map_fields_open_map_rejects_new_key_collision(cx: &mut TestAppContext) {
    check_open_map(MapChange::NewKey, cx).await;
}
#[gpui::test]
async fn map_fields_open_map_preserves_unrelated_change(cx: &mut TestAppContext) {
    check_open_map(MapChange::OtherKey, cx).await;
}
#[gpui::test]
async fn map_fields_open_map_allows_successive_removals(cx: &mut TestAppContext) {
    check_open_map(MapChange::RemoveTwo, cx).await;
}
#[gpui::test]
async fn map_fields_open_map_detects_hidden_value_replacement(cx: &mut TestAppContext) {
    check_open_map(MapChange::Masked, cx).await;
}
