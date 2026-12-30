use super::*;
use gpui::{TestAppContext, VisualTestContext};
use settings::ActivateScript;

fn settle(view: &mut VisualTestContext) {
    view.run_until_parked();
    for _ in 0..3 {
        view.update(|window, cx| window.simulate_next_frame(cx));
        view.run_until_parked();
    }
}

fn click(view: &mut VisualTestContext, selector: &'static str) {
    let bounds = view
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("Missing {selector}"));
    view.simulate_click(bounds.center(), gpui::Modifiers::none());
    settle(view);
}

fn accessible(view: &mut VisualTestContext, role: &str, label: &str) -> bool {
    view.update(|window, _| {
        let tree: serde_json::Value =
            serde_json::from_str(&window.debug_a11y_tree_json().expect("accessibility tree"))
                .expect("tree json");
        tree["nodes"]
            .as_object()
            .expect("nodes")
            .values()
            .any(|node| node["aria"]["role"] == role && node["aria"]["label"] == label)
    })
}

async fn settings_window(
    cx: &mut TestAppContext,
    raw: &str,
) -> (
    Arc<fs::FakeFs>,
    WindowHandle<SettingsWindow>,
    VisualTestContext,
) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let fs = cx.update(|cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("platform keys");
        cx.bind_keys(bindings);
        <dyn fs::Fs>::global(cx).as_fake()
    });
    fs.insert_tree(
        paths::config_dir(),
        serde_json::json!({"settings.json": raw}),
    )
    .await;
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.set_user_settings(raw, cx).expect("user settings")
    });
    let preferences = cx.add_window(|window, cx| {
        window.activate_window();
        SettingsWindow::new(Some(workspace), window, cx)
    });
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    view.simulate_resize(gpui::size(px(626.), px(680.)));
    view.simulate_accessibility_activation();
    settle(&mut view);
    (fs, preferences, view)
}

fn select_all() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    }
}

fn activate(view: &mut VisualTestContext) {
    view.simulate_keystrokes("space");
    view.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("space").expect("space"),
    });
    settle(view);
}

fn done(view: &mut VisualTestContext) {
    let bounds = view
        .debug_bounds("settings-choice-panel")
        .expect("open choices");
    view.simulate_click(
        point(bounds.right() - px(31.), bounds.bottom() - px(22.)),
        gpui::Modifiers::none(),
    );
    settle(view);
    assert!(view.debug_bounds("settings-choice-panel").is_none());
}

fn open_panel<C: Choice>(view: &mut VisualTestContext, selector: &'static str) -> Entity<Panel<C>> {
    let panel = Rc::new(RefCell::new(None));
    let observed = panel.clone();
    let _subscription = view.update(|_, cx| {
        cx.observe_new(move |_: &mut Panel<C>, _, cx| {
            observed.replace(Some(cx.weak_entity()));
        })
    });
    click(view, selector);
    panel
        .borrow()
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .expect("open choices")
}

fn profile() -> SettingsUiFile {
    SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".into(),
        base: settings::ProfileBase::User,
    })
}

fn select_scope(
    preferences: WindowHandle<SettingsWindow>,
    view: &mut VisualTestContext,
    scope: &SettingsUiFile,
) {
    preferences
        .update(view, |owner, window, cx| {
            let index = owner
                .files
                .iter()
                .position(|(file, _)| file == scope)
                .expect("scope");
            owner.change_file(index, window, cx);
        })
        .expect("change scope");
    settle(view);
    view.dispatch_action(search::FocusSearch);
    view.simulate_keystrokes(select_all());
    view.simulate_input("#terminal.detect_venv");
    settle(view);
}

#[gpui::test]
async fn choice_scope_inherited_environment_is_not_a_local_reset_target(cx: &mut TestAppContext) {
    let raw = r#"{
        "terminal":{"detect_venv":{"on":{"activate_script":"fish","directories":["personal"],"venv_name":"personal","conda_manager":"mamba"}}},
        "preview":{"vim_mode":false},"profiles":{"work":{"settings":{"vim_mode":false}}}
    }"#;
    let (fs, preferences, mut view) = settings_window(cx, raw).await;
    for scope in [SettingsUiFile::Layer(UserSettingsLayer::Preview), profile()] {
        select_scope(preferences, &mut view, &scope);
        let panel = open_panel::<Environment>(&mut view, "settings-choice-terminal.detect_venv");
        panel.update_in(&mut view, |panel, window, cx| {
            assert!(!panel.can_reset, "inherited settings cannot be reset");
            assert!(panel.form.local.is_none(), "personal options leaked");
            assert_eq!(
                panel.form.initial,
                VenvSettings::On {
                    activate_script: None,
                    directories: None,
                    venv_name: None,
                    conda_manager: Some(CondaManager::Mamba),
                },
                "the initial form must not retain inherited paths"
            );
            assert_eq!(panel.form.manager, Some(CondaManager::Mamba));
            panel.form.manager = Some(CondaManager::Conda);
            assert!(panel.confirm(false, window, cx));
        });
        settle(&mut view);
    }
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let saved: serde_json::Value = serde_json::from_slice(
        &fs.read_file_sync(paths::settings_file())
            .expect("saved file"),
    )
    .expect("settings");
    assert_eq!(
        saved["terminal"]["detect_venv"]["on"]["venv_name"],
        "personal"
    );
    for layer in [&saved["preview"], &saved["profiles"]["work"]["settings"]] {
        let options = &layer["terminal"]["detect_venv"]["on"];
        assert_eq!(options["conda_manager"], "conda");
        for key in ["venv_name", "directories", "activate_script"] {
            assert!(
                options[key].is_null(),
                "{key} was copied from personal settings"
            );
        }
    }
}

#[gpui::test]
async fn choice_scope_profile_uses_local_options_and_rejects_changed_base(cx: &mut TestAppContext) {
    let raw = r#"{
        "terminal":{"detect_venv":{"on":{"venv_name":"personal"}}},
        "profiles":{"work":{"settings":{"terminal":{"detect_venv":{"on":{"venv_name":"work"}}}}}}
    }"#;
    let (_, owner, mut view) = settings_window(cx, raw).await;
    select_scope(owner, &mut view, &profile());
    let panel = open_panel::<Environment>(&mut view, "settings-choice-terminal.detect_venv");
    let changed = raw.replace(
        r#""work":{"settings""#,
        r#""work":{"base":"default","settings""#,
    );
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_user_settings(&changed, cx)
            .expect("changed profile");
    });
    settle(&mut view);
    panel.update_in(&mut view, |panel, window, cx| {
        assert_eq!(
            panel
                .form
                .local
                .as_ref()
                .and_then(VenvSettings::as_option)
                .map(|v| v.venv_name),
            Some("work")
        );
        panel.form.manager = Some(CondaManager::Conda);
        assert!(!panel.confirm(false, window, cx));
        assert!(panel.error.is_some());
    });
    assert!(
        !owner
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("unchanged")
    );
}

fn rust_page() -> SubPage {
    SubPage::new(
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
    )
}

#[gpui::test]
async fn choice_scope_formatter_rejects_language_navigation(cx: &mut TestAppContext) {
    let (_, owner, mut view) = settings_window(cx, r#"{"formatter":"auto"}"#).await;
    view.simulate_input("#languages.$(language).formatter");
    settle(&mut view);
    let panel =
        open_panel::<Formatters>(&mut view, "settings-choice-languages.$(language).formatter");
    owner
        .update(&mut view, |owner, _, _| {
            owner.sub_page_stack.push(rust_page())
        })
        .expect("language");
    panel.update_in(&mut view, |panel, window, cx| {
        panel.form.steps.first_mut().expect("formatter").kind = Mode::Prettier;
        assert!(!panel.confirm(false, window, cx));
        assert!(panel.error.is_some());
        assert_eq!(
            panel.form.value(cx),
            Ok(FormatterList::Single(Formatter::Prettier))
        );
    });
    settle(&mut view);
    assert!(
        !owner
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("unchanged")
    );
}

#[gpui::test]
async fn choice_scope_language_reset_requires_a_local_value_even_when_it_matches_the_default(
    cx: &mut TestAppContext,
) {
    let raw = r#"{"inlay_hints":{"toggle_on_modifiers_press":{"control":true}}}"#;
    let (_, preferences, mut view) = settings_window(cx, raw).await;
    let field = preferences
        .update(&mut view, |owner, _, _| {
            owner.sub_page_stack.push(rust_page());
            owner
                .pages
                .iter()
                .flat_map(|page| page.items.iter())
                .find_map(|item| {
                    let SettingsPageItem::SettingItem(item) = item else {
                        return None;
                    };
                    item.field
                        .as_any()
                        .downcast_ref::<SettingField<ModifiersContent>>()
                        .copied()
                })
                .expect("modifiers")
        })
        .expect("language page");
    let open = |view: &mut VisualTestContext| {
        view.update(|window, cx| {
            open_choice::<ModifiersContent>(
                "Modifiers",
                field,
                SettingsUiFile::User,
                Some("Rust".into()),
                window,
                cx,
            )
            .expect("Rust modifiers")
        })
    };
    let inherited = open(&mut view);
    inherited.update_in(&mut view, |panel, window, cx| {
        assert!(panel.form.control);
        assert!(!panel.can_reset);
        assert!(!panel.confirm(true, window, cx));
        panel.form.shift = true;
    });
    let reload = |java: usize, cx: &mut TestAppContext| {
        let raw = serde_json::json!({
            "inlay_hints":{"toggle_on_modifiers_press":{"control":true}},
            "languages":{
                "Rust":{"inlay_hints":{"toggle_on_modifiers_press":{"control":true}}},
                "Java":{"tab_size":java}
            }
        });
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&raw.to_string(), cx)
                .expect("language settings");
        });
    };
    reload(2, cx);
    inherited.update_in(&mut view, |panel, window, cx| {
        assert!(!panel.confirm(false, window, cx));
        assert!(panel.form.shift && panel.error.is_some());
    });
    let current = open(&mut view);
    reload(4, cx);
    current.update_in(&mut view, |panel, window, cx| {
        assert!(panel.can_reset);
        assert!(panel.confirm(true, window, cx));
    });
    preferences
        .read_with(&view, |owner, cx| {
            let content = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("draft");
            with_language(Some("Rust".into()), || {
                assert!(field.explicit_value(content).is_none());
                assert!((field.pick)(content).is_some_and(|keys| keys.control));
            });
        })
        .expect("settings");
}

#[gpui::test]
async fn choice_scope_reopening_disabled_profile_never_copies_personal_options(
    cx: &mut TestAppContext,
) {
    let raw = r#"{
        "terminal":{"detect_venv":{"on":{"activate_script":"fish","directories":["personal"],"venv_name":"personal"}}},
        "profiles":{"work":{"settings":{"terminal":{"detect_venv":"off"}}}}
    }"#;
    let (_, preferences, mut view) = settings_window(cx, raw).await;
    select_scope(preferences, &mut view, &profile());
    let panel = open_panel::<Environment>(&mut view, "settings-choice-terminal.detect_venv");
    panel.update_in(&mut view, |panel, window, cx| {
        assert!(panel.can_reset && !panel.form.enabled);
        assert!(panel.form.local.is_none());
        panel.form.enabled = true;
        assert!(panel.confirm(false, window, cx));
    });
    settle(&mut view);
    preferences
        .read_with(&view, |owner, cx| {
            assert_eq!(
                owner
                    .changes
                    .content(&profile(), cx)
                    .and_then(page_data::terminal_project)
                    .and_then(|terminal| terminal.detect_venv.clone()),
                Some(VenvSettings::On {
                    activate_script: None,
                    venv_name: None,
                    directories: None,
                    conda_manager: None
                })
            );
        })
        .expect("current profile");
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Stored,
    UnderDraft,
    Draft,
    Other,
    Scope,
    Reset,
}

async fn check_height_change(change: Change, cx: &mut TestAppContext) {
    let raw = r#"{"terminal":{"line_height":{"custom":1.5}},"preview":{"vim_mode":false}}"#;
    let (fs, preferences, mut view) = settings_window(cx, raw).await;
    let writes = fs.write_count_for_path(paths::settings_file());
    let stage = |view: &mut VisualTestContext, height| {
        preferences
            .update(view, |owner, _, cx| {
                owner.stage(
                    SettingsUiFile::User,
                    |content, _| {
                        content.terminal.get_or_insert_default().line_height =
                            Some(TerminalLineHeight::Custom(height));
                    },
                    cx,
                );
            })
            .expect("staged elsewhere");
    };
    if change == Change::UnderDraft {
        stage(&mut view, 1.6);
    }
    view.simulate_input("#terminal.line_height");
    settle(&mut view);
    let panel = open_panel::<LineHeight>(&mut view, "settings-choice-terminal.line_height");
    click(&mut view, "choice-input-Line Height");
    view.simulate_keystrokes(select_all());
    view.simulate_input("1.8");
    match change {
        Change::Draft => stage(&mut view, 1.7),
        Change::Scope => preferences
            .update(&mut view, |owner, window, cx| {
                let scope = SettingsUiFile::Layer(UserSettingsLayer::Preview);
                let index = owner
                    .files
                    .iter()
                    .position(|(file, _)| *file == scope)
                    .expect("preview");
                owner.change_file(index, window, cx);
                assert_eq!(owner.current_file, scope);
            })
            .expect("switch layer"),
        _ => {
            let height = if change == Change::Other { 1.5 } else { 1.7 };
            let next =
                serde_json::json!({"terminal":{"line_height":{"custom":height}},"vim_mode":true})
                    .to_string();
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&next, cx).expect("external edit");
            });
        }
    }
    settle(&mut view);
    if matches!(change, Change::Scope | Change::Reset) {
        panel.update_in(&mut view, |panel, window, cx| {
            assert!(!panel.confirm(change == Change::Reset, window, cx));
        });
    } else {
        view.simulate_keystrokes("enter");
    }
    settle(&mut view);
    if change == Change::Other {
        assert!(view.debug_bounds("settings-choice-panel").is_none());
    } else {
        let message = ui::t("Settings changed. Reopen this list.");
        panel.read_with(&view, |panel, cx| {
            assert_eq!(panel.error, Some(message));
            assert_eq!(panel.form.custom.read(cx), "1.8");
        });
        if change == Change::Scope {
            // A scope switch replaces the content subtree. A late callback from
            // the detached editor cannot commit or affect the new popup.
            assert!(view.debug_bounds("settings-choice-panel").is_none());
            let current =
                open_panel::<LineHeight>(&mut view, "settings-choice-terminal.line_height");
            current.read_with(&view, |panel, cx| {
                assert!(panel.error.is_none() && !panel.can_reset);
                assert_eq!(panel.form.custom.read(cx), "1.5");
            });
            assert!(!accessible(&mut view, "Alert", message));
        } else {
            assert!(accessible(&mut view, "Alert", message));
        }
        view.simulate_keystrokes("escape");
        settle(&mut view);
        assert!(view.debug_bounds("settings-choice-panel").is_none());
    }
    preferences
        .read_with(&view, |owner, cx| {
            let value = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(|content| content.terminal.as_ref()?.line_height.clone());
            let expected = match change {
                Change::Other => 1.8,
                Change::UnderDraft => 1.6,
                Change::Scope => 1.5,
                _ => 1.7,
            };
            assert_eq!(value, Some(TerminalLineHeight::Custom(expected)));
            assert!(
                !owner
                    .changes
                    .modified(&SettingsUiFile::Layer(UserSettingsLayer::Preview))
            );
        })
        .expect("preserved scope");
    assert_eq!(fs.write_count_for_path(paths::settings_file()), writes);
}

#[gpui::test]
async fn choice_formatter_add_stays_above_the_scrollable_chain(cx: &mut TestAppContext) {
    let raw = r#"{"formatter":[{"external":{"command":"example-formatter","arguments":["--file","example.rs"]}},{"code_action":"source.organizeImports"}]}"#;
    let (_, owner, mut view) = settings_window(cx, raw).await;
    view.simulate_input("#languages.$(language).formatter");
    settle(&mut view);
    let panel =
        open_panel::<Formatters>(&mut view, "settings-choice-languages.$(language).formatter");
    let header = |view: &mut VisualTestContext| {
        let add = view
            .debug_bounds("choice-add-formatter")
            .expect("add formatter");
        let bounds = view
            .debug_bounds("settings-choice-panel")
            .expect("formatter popup");
        let viewport = panel.read_with(view, |panel, _| panel.scroll.bounds());
        assert!(
            add.top() >= bounds.top()
                && add.right() <= bounds.right()
                && add.bottom() <= viewport.top(),
            "add {add:?} above {viewport:?} in {bounds:?}"
        );
        // The anchored popup itself may move when its body grows.
        (
            add.top() - bounds.top(),
            bounds.right() - add.right(),
            add.size,
        )
    };
    let before = header(&mut view);
    view.simulate_keystrokes("tab");
    activate(&mut view);
    panel.read_with(&view, |panel, _| assert_eq!(panel.form.steps.len(), 3));
    assert_eq!(header(&mut view), before);
    click(&mut view, "choice-add-formatter");
    panel.read_with(&view, |panel, _| {
        assert_eq!(panel.form.steps.len(), 4);
        assert!(panel.scroll.offset().y < px(0.));
    });
    assert_eq!(header(&mut view), before);
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(
        !owner
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("cancelled list")
    );
}

#[gpui::test]
async fn choice_scope_rejects_reloaded_value(cx: &mut TestAppContext) {
    check_height_change(Change::Stored, cx).await;
}

#[gpui::test]
async fn choice_scope_rejects_reload_under_an_existing_draft(cx: &mut TestAppContext) {
    check_height_change(Change::UnderDraft, cx).await;
}

#[gpui::test]
async fn choice_scope_rejects_newer_draft(cx: &mut TestAppContext) {
    check_height_change(Change::Draft, cx).await;
}

#[gpui::test]
async fn choice_scope_accepts_unrelated_change(cx: &mut TestAppContext) {
    check_height_change(Change::Other, cx).await;
}

#[gpui::test]
async fn choice_scope_rejects_layer_switch(cx: &mut TestAppContext) {
    check_height_change(Change::Scope, cx).await;
}

#[gpui::test]
async fn choice_scope_rejects_reset_after_reload(cx: &mut TestAppContext) {
    check_height_change(Change::Reset, cx).await;
}

#[gpui::test]
async fn virtual_environment_off_warns_and_reenable_restores_the_pending_options(
    cx: &mut TestAppContext,
) {
    let raw = r#"{"terminal":{"detect_venv":{"on":{"activate_script":"fish","venv_name":"sdk","directories":["dir one",".venv"],"conda_manager":"mamba","other":42}}}}"#;
    let (fs, preferences, mut view) = settings_window(cx, raw).await;
    let before = fs.write_count_for_path(paths::settings_file());
    view.simulate_input("#terminal.detect_venv");
    settle(&mut view);
    let turn_off = |view: &mut VisualTestContext| {
        click(view, "settings-choice-terminal.detect_venv");
        view.simulate_keystrokes("tab");
        activate(view);
        assert!(accessible(
            view,
            "Alert",
            ui::t("Turning this off removes the configured environment options.")
        ));
    };
    turn_off(&mut view);
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(
        !preferences
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("cancel")
    );
    turn_off(&mut view);
    done(&mut view);
    preferences
        .read_with(&view, |owner, cx| {
            let value = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(|content| content.terminal.as_ref()?.project.detect_venv.clone());
            assert_eq!(value, Some(VenvSettings::Off));
        })
        .expect("staged disable");
    click(&mut view, "settings-choice-terminal.detect_venv");
    view.simulate_keystrokes("tab tab");
    activate(&mut view);
    done(&mut view);
    assert!(
        !preferences
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("restored")
    );
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
    assert_eq!(
        fs.read_file_sync(paths::settings_file()).expect("original"),
        raw.as_bytes()
    );

    click(&mut view, "settings-choice-terminal.detect_venv");
    view.simulate_keystrokes("tab tab tab tab");
    activate(&mut view);
    done(&mut view);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let mut expected: serde_json::Value = serde_json::from_str(raw).expect("fixture");
    expected["terminal"]["detect_venv"]["on"]["conda_manager"] = "conda".into();
    let saved: serde_json::Value = serde_json::from_slice(
        &fs.read_file_sync(paths::settings_file())
            .expect("new manager"),
    )
    .expect("saved preferences");
    assert_eq!(saved, expected);
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before + 1);
}

#[gpui::test]
async fn terminal_choice_retains_invalid_input_then_stages_and_applies_once(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) =
        settings_window(cx, r#"{"terminal":{"line_height":{"custom":1.5}}}"#).await;
    let before = fs.write_count_for_path(paths::settings_file());
    view.simulate_input("#terminal.line_height");
    settle(&mut view);
    click(&mut view, "settings-choice-terminal.line_height");
    assert!(accessible(&mut view, "Dialog", ui::t("Line Height")));
    assert!(accessible(&mut view, "TextInput", ui::t("Line Height")));
    let panel = view
        .debug_bounds("settings-choice-panel")
        .expect("choice panel");
    assert!(panel.left() >= px(0.) && panel.right() <= px(626.) && panel.bottom() <= px(680.));
    view.simulate_keystrokes("tab");
    view.update(|window, _| {
        assert!(
            window
                .context_stack()
                .iter()
                .any(|context| context.contains("SettingsChoice"))
        );
    });

    let select_all = select_all();
    click(&mut view, "choice-input-Line Height");
    view.simulate_keystrokes(select_all);
    view.simulate_input("0.5");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(accessible(
        &mut view,
        "Alert",
        ui::t("Use a line height of at least 1 with up to two decimal places.")
    ));
    assert!(
        !preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("no invalid draft")
    );
    view.simulate_keystrokes(select_all);
    view.simulate_input("1.35");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-choice-panel").is_none());
    let value = |view: &VisualTestContext| {
        preferences
            .read_with(view, |settings, cx| {
                settings
                    .changes
                    .content(&SettingsUiFile::User, cx)
                    .and_then(|content| content.terminal.as_ref()?.line_height.clone())
            })
            .expect("settings")
    };
    assert_eq!(value(&view), Some(TerminalLineHeight::Custom(1.35)));
    click(&mut view, "settings-choice-terminal.line_height");
    click(&mut view, "choice-input-Line Height");
    view.simulate_keystrokes(select_all);
    view.simulate_input("1.70");
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(view.debug_bounds("settings-choice-panel").is_none());
    assert_eq!(value(&view), Some(TerminalLineHeight::Custom(1.35)));
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before + 1);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs.read_file_sync(paths::settings_file()).expect("saved"))
            .expect("valid preferences");
    assert_eq!(saved["terminal"]["line_height"]["custom"], 1.35);
}

#[gpui::test]
async fn formatter_choice_edits_one_argument_and_preserves_the_chain_across_pages(
    cx: &mut TestAppContext,
) {
    let raw = r#"{"formatter":[{"external":{"command":"test formatter","arguments":["--file","source path",""]}},{"code_action":"source.fixAll"}]}"#;
    let (fs, preferences, mut view) = settings_window(cx, raw).await;
    let before = fs.write_count_for_path(paths::settings_file());
    view.simulate_input("#languages.$(language).formatter");
    settle(&mut view);
    click(&mut view, "settings-choice-languages.$(language).formatter");
    assert!(accessible(&mut view, "Dialog", ui::t("Formatter")));
    click(&mut view, "choice-input-Arguments 2");
    view.simulate_keystrokes(select_all());
    view.simulate_input("new path with spaces");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-choice-panel").is_none());
    view.dispatch_action(search::FocusSearch);
    view.simulate_keystrokes(select_all());
    view.simulate_input("#terminal.detect_venv");
    settle(&mut view);
    click(&mut view, "settings-choice-terminal.detect_venv");
    assert!(accessible(&mut view, "Button", "Conda"));
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(
        preferences
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("draft")
    );
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before + 1);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs.read_file_sync(paths::settings_file()).expect("saved"))
            .expect("valid preferences");
    assert_eq!(
        saved["formatter"],
        serde_json::json!([
            {"external": {"command": "test formatter", "arguments": ["--file", "new path with spaces", ""]}},
            {"code_action":"source.fixAll"}
        ])
    );
    assert!(saved.get("terminal").is_none());
}

#[gpui::test]
async fn modifier_choices_support_keyboard_activation_and_apply(cx: &mut TestAppContext) {
    let (fs, _, mut view) = settings_window(cx, "{}").await;
    let before = fs.write_count_for_path(paths::settings_file());
    view.simulate_input("#languages.$(language).inlay_hints.toggle_on_modifiers_press");
    settle(&mut view);
    click(
        &mut view,
        "settings-choice-languages.$(language).inlay_hints.toggle_on_modifiers_press",
    );
    assert!(accessible(&mut view, "Switch", "Ctrl"));
    view.simulate_keystrokes("tab");
    settle(&mut view);
    activate(&mut view);
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert!(view.debug_bounds("settings-choice-panel").is_none());
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before + 1);
    let saved: serde_json::Value = serde_json::from_slice(
        &fs.read_file_sync(paths::settings_file())
            .expect("user file"),
    )
    .expect("valid preferences");
    let modifiers = &saved["inlay_hints"]["toggle_on_modifiers_press"];
    assert_eq!(
        serde_json::from_value::<ModifiersContent>(modifiers.clone()).expect("saved modifier set"),
        ModifiersContent {
            control: true,
            ..Default::default()
        }
    );
}

#[gpui::test]
async fn modifier_choices_edit_the_captured_language_only(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = settings_window(cx, "{}").await;
    let field = preferences
        .read_with(&view, |owner, _| {
            owner
                .pages
                .iter()
                .flat_map(|page| page.items.iter())
                .find_map(|item| {
                    let SettingsPageItem::SettingItem(item) = item else {
                        return None;
                    };
                    item.field
                        .as_any()
                        .downcast_ref::<SettingField<ModifiersContent>>()
                        .copied()
                })
        })
        .expect("settings")
        .expect("modifiers");
    let writer = with_language(Some("Rust".into()), || field.writer(SettingsUiFile::User));
    let keys = ModifiersContent {
        control: true,
        alt: true,
        shift: true,
        platform: true,
        function: true,
    };
    view.update(|window, cx| {
        with_language(Some("Python".into()), || {
            writer(Some(keys.clone()), window, cx)
        })
        .expect("draft");
    });
    settle(&mut view);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let saved: serde_json::Value = serde_json::from_slice(
        &fs.read_file_sync(paths::settings_file())
            .expect("user file"),
    )
    .expect("valid preferences");
    assert_eq!(
        saved["languages"]["Rust"]["inlay_hints"]["toggle_on_modifiers_press"],
        serde_json::to_value(keys).expect("keys")
    );
    assert!(saved["languages"].get("Python").is_none());
    assert!(saved.get("inlay_hints").is_none());
}

#[gpui::test]
fn formatter_choices_reorder_steps_and_verbatim_arguments(cx: &mut TestAppContext) {
    let list = FormatterList::Vec(vec![
        Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific {
            name: "ruff".into(),
        }),
        Formatter::External {
            command: "/tools/format file".into(),
            arguments: Some(vec![
                "--name".into(),
                "a b".into(),
                "".into(),
                "--name".into(),
            ]),
        },
        Formatter::CodeAction("source.fixAll".into()),
    ]);
    cx.read(|cx| {
        let mut fields = Formatters::new(list.clone(), None);
        assert_eq!(fields.value(cx), Ok(list.clone()));
        fields.steps[1].kind = Mode::Auto;
        assert_eq!(fields.value(cx).expect("mode").as_ref().len(), 3);
        fields.steps[1].kind = Mode::External;
        assert_eq!(fields.value(cx), Ok(list));
        edit_rows(&mut fields.steps[1].arguments.rows, 1, RowAction::Up);
        edit_rows(&mut fields.steps, 1, RowAction::Down);
        edit_rows(&mut fields.steps, 0, RowAction::Remove);
        assert_eq!(
            fields.value(cx),
            Ok(FormatterList::Vec(vec![
                Formatter::CodeAction("source.fixAll".into()),
                Formatter::External {
                    command: "/tools/format file".into(),
                    arguments: Some(vec![
                        "a b".into(),
                        "--name".into(),
                        "".into(),
                        "--name".into()
                    ]),
                },
            ]))
        );
        edit_rows(&mut fields.steps, 1, RowAction::Remove);
        assert!(matches!(fields.value(cx), Ok(FormatterList::Vec(steps)) if steps.len() == 1));
    });
}

#[gpui::test]
fn formatter_choices_preserve_single_and_empty_shapes_and_validate(cx: &mut TestAppContext) {
    cx.read(|cx| {
        for value in [
            FormatterList::Vec(vec![]),
            FormatterList::Single(Formatter::None),
            FormatterList::Single(Formatter::Auto),
            FormatterList::Single(Formatter::Prettier),
            FormatterList::Single(Formatter::LanguageServer(
                LanguageServerFormatterSpecifier::Current,
            )),
            FormatterList::Single(Formatter::External {
                command: "tool".into(),
                arguments: None,
            }),
            FormatterList::Single(Formatter::External {
                command: "tool".into(),
                arguments: Some(vec![]),
            }),
        ] {
            assert_eq!(Formatters::new(value.clone(), None).value(cx), Ok(value));
        }
        let mut fields = Formatters::new(FormatterList::default(), None);
        for mode in [Mode::NamedServer, Mode::External, Mode::CodeAction] {
            fields.steps[0].kind = mode;
            assert!(fields.value(cx).is_err());
        }
    });
}

#[gpui::test]
fn virtual_environment_choices_preserve_all_optional_fields(cx: &mut TestAppContext) {
    cx.read(|cx| {
        let enabled = VenvSettings::On {
            activate_script: Some(ActivateScript::Pyenv),
            conda_manager: Some(CondaManager::Micromamba),
            directories: Some(vec!["folder one".into(), ".venv".into()]),
            venv_name: Some("env 3".into()),
        };
        let mut fields = Environment::new(VenvSettings::Off, Some(enabled.clone()));
        assert_eq!(fields.value(cx), Ok(VenvSettings::Off));
        fields.enabled = true;
        assert_eq!(fields.value(cx), Ok(enabled.clone()));
        fields.manager = Some(CondaManager::Conda);
        let mut expected = enabled.clone();
        if let VenvSettings::On { conda_manager, .. } = &mut expected {
            *conda_manager = Some(CondaManager::Conda);
        }
        assert_eq!(fields.value(cx), Ok(expected.clone()));
        fields.enabled = false;
        assert_eq!(fields.value(cx), Ok(VenvSettings::Off));
        fields.enabled = true;
        assert_eq!(fields.value(cx), Ok(expected));
        for directories in [None, Some(vec![])] {
            let minimal = VenvSettings::On {
                activate_script: None,
                conda_manager: None,
                directories,
                venv_name: None,
            };
            assert_eq!(
                Environment::new(minimal.clone(), Some(minimal.clone())).value(cx),
                Ok(minimal)
            );
        }
        let mut inherited = Environment::new(enabled, None);
        inherited.manager = Some(CondaManager::Mamba);
        assert_eq!(
            inherited.value(cx),
            Ok(VenvSettings::On {
                activate_script: None,
                directories: None,
                venv_name: None,
                conda_manager: Some(CondaManager::Mamba),
            })
        );
    });
}

#[test]
fn line_height_choices_match_the_terminal_and_serialized_precision() {
    for raw in ["", "0.99", "-1", "NaN", "inf", "1e40", "1.234"] {
        assert!(parse_height(raw).is_err(), "{raw}");
    }
    assert_eq!(parse_height("1"), Ok(TerminalLineHeight::Custom(1.)));
    assert_eq!(parse_height("1.35"), Ok(TerminalLineHeight::Custom(1.35)));
}

#[gpui::test]
async fn native_choices_use_typed_controls_in_both_scopes(cx: &mut TestAppContext) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let preferences = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    preferences
        .read_with(cx, |settings, cx| {
            let fields = settings
                .pages
                .iter()
                .flat_map(|page| page.items.iter())
                .filter_map(|item| {
                    let SettingsPageItem::SettingItem(item) = item else {
                        return None;
                    };
                    Some((item.field.json_path()?, item))
                })
                .collect::<HashMap<_, _>>();
            let renderers = cx.global::<SettingFieldRenderer>().renderers.borrow();
            for (path, kind, project) in [
                (
                    "languages.$(language).formatter",
                    TypeId::of::<settings::FormatterList>(),
                    true,
                ),
                (
                    "terminal.detect_venv",
                    TypeId::of::<settings::VenvSettings>(),
                    true,
                ),
                (
                    "terminal.line_height",
                    TypeId::of::<settings::TerminalLineHeight>(),
                    false,
                ),
                (
                    "languages.$(language).inlay_hints.toggle_on_modifiers_press",
                    TypeId::of::<settings::ModifiersContent>(),
                    true,
                ),
            ] {
                let field = fields.get(path).expect("built-in setting");
                assert_eq!(
                    AnySettingField::type_id(field.field.as_ref()),
                    kind,
                    "{path} still uses an unimplemented field"
                );
                assert!(renderers.contains_key(&kind), "No control for {path}");
                assert!(field.files.contains(USER));
                assert_eq!(field.files.contains(PROJECT), project);
            }
        })
        .expect("settings window");
}
