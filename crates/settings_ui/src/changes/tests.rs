use super::*;
use fs::{FakeFs, Fs as _};
use gpui::{TestAppContext, VisualTestContext};

#[test]
fn language_page_does_not_change_the_target_of_other_settings_windows() {
    let page = SubPage::new(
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
    );
    assert!(
        capture_language().is_none(),
        "an unrelated window must still edit defaults"
    );
    drop(page);
}

async fn user_editor(
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, WindowHandle<SettingsWindow>, VisualTestContext) {
    let (source, _) = crate::test::keymap_settings_source(cx).await;
    let fs = cx.update(|cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("platform keymap");
        cx.bind_keys(bindings);
        <dyn fs::Fs>::global(cx).as_fake()
    });
    fs.insert_tree(
        paths::config_dir(),
        serde_json::json!({
            "settings.json": "{ // preserve the user's note\n  \"vim_mode\": false\n}"
        }),
    )
    .await;
    let raw = fs.load(paths::settings_file()).await.expect("settings");
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.set_user_settings(&raw, cx).expect("user overrides")
    });
    let preferences = cx.add_window(|window, cx| {
        window.activate_window();
        SettingsWindow::new(Some(source), window, cx)
    });
    let view = VisualTestContext::from_window(preferences.into(), cx);
    view.simulate_resize(gpui::size(px(626.), px(680.)));
    view.run_until_parked();
    (fs, preferences, view)
}

fn change_vim(value: bool, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        update_settings_file(
            SettingsUiFile::User,
            Some("vim_mode"),
            window,
            cx,
            move |content, _| content.vim_mode = Some(value),
        )
        .expect("stage");
    });
    cx.run_until_parked();
}

fn apply_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    }
}

fn accept_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    }
}

#[gpui::test]
async fn settings_window_applies_once_and_keeps_navigation_after_save(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let before = fs.write_count_for_path(path);
    change_vim(true, &mut view);
    preferences
        .update(&mut view, |window_state, window, cx| {
            assert!(window_state.changes.modified(&SettingsUiFile::User));
            assert_eq!(
                window_state
                    .changes
                    .value(&SettingsUiFile::User, |content| content.vim_mode, cx)
                    .1,
                Some(true)
            );
            assert_eq!(
                SettingsStore::global(cx)
                    .get_content_for_file(SettingsFile::User)
                    .and_then(|settings| settings.vim_mode),
                Some(false)
            );
            window_state.open_root_page("Appearance", window, cx);
            window_state.search_bar.focus_handle(cx).focus(window, cx);
        })
        .expect("settings");
    assert_eq!(fs.write_count_for_path(path), before);
    view.simulate_keystrokes(apply_key());
    view.simulate_keystrokes(apply_key());
    view.run_until_parked();
    assert_eq!(fs.write_count_for_path(path), before + 1);
    let text = fs.load(path).await.expect("saved");
    assert!(text.contains("preserve the user's note"));
    assert_eq!(
        settings::parse_json_with_comments::<serde_json::Value>(&text).expect("jsonc")["vim_mode"],
        true
    );
    preferences
        .read_with(&view, |settings, _| {
            assert!(!settings.changes.dirty() && !settings.changes.saving);
            assert!(settings.changes.failed.is_none());
            assert_eq!(settings.current_page().title, "Appearance");
        })
        .expect("Apply must keep the window");
    view.dispatch_action(search::FocusSearch);
    view.run_until_parked();
    preferences
        .update(&mut view, |settings, window, cx| {
            assert!(settings.search_bar.focus_handle(cx).is_focused(window));
        })
        .expect("keyboard focus after Apply");
    view.simulate_keystrokes(accept_key());
    view.run_until_parked();
    assert!(preferences.read_with(&view, |_, _| ()).is_err());
    assert_eq!(fs.write_count_for_path(path), before + 1);
}

#[gpui::test]
async fn settings_window_keeps_draft_and_retries_after_invalid_file(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    change_vim(true, &mut view);
    fs.insert_file(path, b"{ invalid".to_vec()).await;
    let writes = fs.write_count_for_path(path);
    view.dispatch_action(AcceptSettings);
    view.run_until_parked();
    preferences
        .read_with(&view, |settings, cx| {
            assert!(!settings.changes.saving && settings.changes.dirty());
            assert!(
                settings
                    .changes
                    .failed
                    .as_ref()
                    .is_some_and(|(file, reason)| *file == SettingsUiFile::User
                        && *reason == ui::t("Fix the invalid settings file and try again."))
            );
            assert_eq!(
                settings
                    .changes
                    .content(&SettingsUiFile::User, cx)
                    .and_then(|settings| settings.vim_mode),
                Some(true)
            );
        })
        .expect("failed OK must leave the window open");
    assert_eq!(fs.write_count_for_path(path), writes);
    assert_eq!(fs.load(path).await.expect("invalid settings"), "{ invalid");
    fs.insert_file(
        path,
        br#"{"vim_mode": false, "unknown_neighbor": 42}"#.to_vec(),
    )
    .await;
    let writes = fs.write_count_for_path(path);
    view.dispatch_action(ApplySettings);
    view.run_until_parked();
    let saved = fs.load(path).await.expect("saved");
    let json = settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("jsonc");
    assert_eq!(json["vim_mode"], true);
    assert_eq!(json["unknown_neighbor"], 42);
    assert_eq!(fs.write_count_for_path(path), writes + 1);
    preferences
        .read_with(&view, |settings, _| {
            assert!(!settings.changes.saving && !settings.changes.dirty());
            assert!(settings.changes.failed.is_none());
        })
        .expect("settings");
}

#[gpui::test]
async fn settings_window_reverts_and_cancels_without_writing(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let before = fs.write_count_for_path(path);
    change_vim(true, &mut view);
    preferences
        .update(&mut view, |settings, window, cx| {
            settings.revert_scope(window, cx)
        })
        .expect("reset");
    view.run_until_parked();
    assert!(
        !preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("reverted")
    );
    change_vim(true, &mut view);
    view.dispatch_action(workspace::CloseWindow);
    view.run_until_parked();
    assert!(view.has_pending_prompt());
    view.simulate_prompt_answer("Cancel");
    view.run_until_parked();
    assert!(
        preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("cancelled close")
    );
    view.dispatch_action(workspace::CloseWindow);
    view.run_until_parked();
    view.simulate_prompt_answer("Discard Changes");
    view.run_until_parked();
    assert!(preferences.read_with(&view, |_, _| ()).is_err());
    assert_eq!(fs.write_count_for_path(path), before);
}

#[gpui::test]
async fn settings_window_retries_only_the_scope_that_failed(cx: &mut TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust};
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let (fs, preferences, mut view) = user_editor(cx).await;
    let root = std::path::Path::new("/settings-root");
    let path = root.join(".zed/settings.json");
    fs.insert_tree(
        root,
        serde_json::json!({".zed":{"settings.json":"{ invalid"}}),
    )
    .await;
    let project = preferences
        .read_with(&view, |settings, cx| {
            let source = settings.original_window.expect("owner");
            source
                .read(cx)
                .expect("open project")
                .workspace()
                .read(cx)
                .project()
                .clone()
        })
        .expect("settings");
    let tree = project
        .update(&mut view, |project, cx| {
            project.create_worktree(root, true, cx)
        })
        .await
        .expect("local root");
    let id = tree.read_with(&view, |tree, _| tree.id());
    project.update(&mut view, |project, cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &project.worktree_store(),
                    [PathTrust::Worktree(id)].into_iter().collect(),
                    cx,
                );
            });
    });
    view.run_until_parked();

    let personal = paths::settings_file();
    let before = fs.write_count_for_path(personal);
    let scope = SettingsUiFile::Project((id, RelPath::empty().to_owned().into_arc()));
    change_vim(true, &mut view);
    preferences
        .update(&mut view, |settings, window, cx| {
            settings.fetch_files(window, cx);
            let index = settings
                .files
                .iter()
                .position(|(file, _)| *file == scope)
                .expect("project scope");
            settings.change_file(index, window, cx);
            settings.stage(
                scope.clone(),
                |settings, _| {
                    settings.project.all_languages.defaults.tab_size = NonZeroU32::new(7);
                },
                cx,
            );
            assert_eq!(settings.changes.pending.len(), 2);
        })
        .expect("two scopes");
    let writes = fs.write_count_for_path(&path);
    view.dispatch_action(AcceptSettings);
    view.run_until_parked();
    preferences
        .read_with(&view, |settings, _| {
            assert_eq!(settings.changes.pending.len(), 1);
            assert!(settings.changes.modified(&scope));
            assert_eq!(settings.current_file, scope);
            assert_eq!(
                settings.changes.failed.as_ref().map(|(scope, _)| scope),
                Some(&scope)
            );
        })
        .expect("unapplied draft");
    assert_eq!(fs.write_count_for_path(personal), before + 1);
    assert_eq!(fs.write_count_for_path(&path), writes);
    assert_eq!(fs.load(&path).await.expect("bad file"), "{ invalid");

    fs.insert_file(&path, b"{ // external edit\n  \"other\": true\n}".to_vec())
        .await;
    view.run_until_parked();
    let writes = fs.write_count_for_path(&path);
    view.dispatch_action(ApplySettings);
    view.run_until_parked();
    preferences
        .read_with(&view, |settings, _| {
            assert!(
                settings.changes.failed.is_none(),
                "{:?}",
                settings.changes.failed
            );
            assert!(!settings.changes.dirty());
        })
        .expect("successful retry");
    let saved = fs.load(&path).await.expect("project settings");
    let json =
        settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("project file");
    assert!(saved.contains("// external edit"));
    assert_eq!(json["tab_size"], 7);
    assert_eq!(json["other"], true);
    assert!(json.get("vim_mode").is_none());
    assert_eq!(fs.write_count_for_path(&path), writes + 1);
    assert_eq!(fs.write_count_for_path(personal), before + 1);
}

#[gpui::test]
async fn settings_window_layers_use_separate_drafts_and_inheritance(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let original = r#"{
      // Preserve unrelated profiles and general preferences.
      "vim_mode": true,
      "profiles": {
        "work": { "settings": {} },
        "build": { "base": "default", "settings": {} }
      }
    }"#;
    fs.insert_file(path, original.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(original, cx)
                .expect("personal settings");
        });
    });
    view.run_until_parked();
    let work = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".to_owned(),
        base: settings::ProfileBase::User,
    });
    let build = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "build".to_owned(),
        base: settings::ProfileBase::Default,
    });
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    let before = fs.write_count_for_path(path);
    preferences
        .update(&mut view, |settings, window, cx| {
            let value = |settings: &SettingsWindow, file: &SettingsUiFile, cx: &App| {
                settings
                    .changes
                    .value(file, |content| content.vim_mode, cx)
                    .1
            };
            assert!(settings.files.iter().any(|(file, _)| file == &work));
            assert_eq!(value(settings, &work, cx), Some(true));
            assert_eq!(value(settings, &build, cx), Some(false));
            settings.stage(
                work.clone(),
                |settings, _| settings.vim_mode = Some(false),
                cx,
            );
            assert_eq!(value(settings, &work, cx), Some(false));
            assert_eq!(value(settings, &SettingsUiFile::User, cx), Some(true));
            assert_eq!(value(settings, &preview, cx), Some(true));
            settings.edit_preview_settings(window, cx);
        })
        .expect("switch to preview");
    view.run_until_parked();
    preferences
        .update(&mut view, |settings, _, cx| {
            assert_eq!(settings.current_file, preview);
            settings.stage(
                preview.clone(),
                |settings, _| settings.helix_mode = Some(false),
                cx,
            );
            assert_eq!(settings.changes.pending.len(), 2);
            assert!(!settings.changes.modified(&SettingsUiFile::User));
        })
        .expect("independent overlays");
    assert_eq!(fs.write_count_for_path(path), before);
    view.dispatch_action(ApplySettings);
    view.run_until_parked();
    preferences
        .read_with(&view, |settings, _| {
            assert!(
                settings.changes.failed.is_none(),
                "{:?}",
                settings.changes.failed
            );
            assert!(!settings.changes.dirty());
        })
        .expect("applied profiles");
    let text = fs.load(path).await.expect("saved settings");
    let json =
        settings::parse_json_with_comments::<serde_json::Value>(&text).expect("valid settings");
    assert!(text.contains("Preserve unrelated profiles"));
    assert_eq!(json["vim_mode"], true);
    assert!(json.get("helix_mode").is_none());
    assert_eq!(json["profiles"]["work"]["settings"]["vim_mode"], false);
    assert_eq!(json["preview"]["helix_mode"], false);
    assert_eq!(json["profiles"]["build"]["base"], "default");
}

fn setting<T: 'static>(settings: &SettingsWindow, path: &str) -> SettingField<T> {
    let field = settings
        .pages
        .iter()
        .flat_map(|page| page.items.iter())
        .find_map(|item| match item {
            SettingsPageItem::SettingItem(item) if item.field.json_path() == Some(path) => {
                Some(item)
            }
            SettingsPageItem::DynamicItem(section) => section
                .fields
                .iter()
                .flatten()
                .find(|item| item.field.json_path() == Some(path)),
            _ => None,
        })
        .expect("setting row");
    field
        .field
        .as_any()
        .downcast_ref::<SettingField<T>>()
        .copied()
        .expect("setting type")
}

#[gpui::test]
async fn terminal_arguments_edit_the_project_shell_and_preserve_other_values(
    cx: &mut TestAppContext,
) {
    let (_, preferences, view) = user_editor(cx).await;
    let field = preferences
        .read_with(&view, |settings, _| {
            setting::<Vec<String>>(settings, "terminal.shell.args")
        })
        .expect("settings");
    let original = r#"{"terminal":{"shell":{"with_arguments":{"program":"sh","args":["-l"],"title_override":"Local"}},"env":{"LANG":"C"}}}"#;
    let project = settings::parse_json_with_comments::<settings::ProjectSettingsContent>(original)
        .expect("terminal");
    let mut content = SettingsContent {
        project,
        ..Default::default()
    };
    assert_eq!(
        (field.pick)(&content).map(Vec::as_slice),
        Some(["-l".to_owned()].as_slice())
    );
    let mut draft = SettingsDraft::new(&content);
    let args = vec![
        "-c".to_string(),
        "echo quoted words".to_string(),
        String::new(),
    ];
    let mut view = view;
    view.update(|_, cx| draft.edit(|settings| (field.write)(settings, Some(args.clone()), cx)));
    let merged = draft.merge_text(original).expect("applied project shell");
    let json =
        settings::parse_json_with_comments::<serde_json::Value>(&merged).expect("valid terminal");
    assert_eq!(
        json["terminal"]["shell"]["with_arguments"]["args"],
        serde_json::json!(args)
    );
    assert_eq!(
        json["terminal"]["shell"]["with_arguments"]["title_override"],
        "Local"
    );
    assert_eq!(json["terminal"]["shell"]["with_arguments"]["program"], "sh");
    assert_eq!(json["terminal"]["env"]["LANG"], "C");
    view.update(|_, cx| (field.write)(&mut content, None, cx));
    assert_eq!((field.pick)(&content).map(Vec::len), Some(0));
}

#[gpui::test]
async fn inherited_shell_arguments_create_only_the_new_scopes_command(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let personal = paths::settings_file();
    let original = r#"{
       "terminal": {
         "shell": {"with_arguments":{"program":"example-shell","args":["personal-flag"],"title_override":"Personal"}},
         "env": {"SAMPLE_PERSONAL":"never inherit into file"}
       }
    }"#;
    fs.insert_file(personal, original.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(original, cx)
                .expect("user settings");
        });
    });
    view.run_until_parked();
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    preferences
        .update(&mut view, |settings, window, cx| {
            let arguments = setting::<Vec<String>>(settings, "terminal.shell.args");
            assert_eq!(
                settings
                    .changes
                    .value(&preview, arguments.pick, cx)
                    .1
                    .map(Vec::len),
                Some(1)
            );
            arguments.writer(preview.clone())(Some(vec!["--preview".to_owned()]), window, cx)
                .expect("stage arguments");
        })
        .expect("settings window");
    view.run_until_parked();
    preferences
        .read_with(&view, |settings, _| {
            assert!(settings.changes.modified(&preview))
        })
        .expect("preview draft");
    view.dispatch_action(ApplySettings);
    view.run_until_parked();
    let body = fs.load(personal).await.expect("saved preferences");
    let saved = settings::parse_json_with_comments::<serde_json::Value>(&body).expect("settings");
    let before: serde_json::Value = serde_json::from_str(original).expect("personal");
    assert_eq!(saved["terminal"], before["terminal"]);
    let terminal = &saved["preview"]["terminal"];
    assert!(terminal.get("env").is_none());
    let shell = &terminal["shell"]["with_arguments"];
    assert_eq!(shell["program"], "example-shell");
    assert_eq!(shell["args"], serde_json::json!(["--preview"]));
    assert!(shell["title_override"].is_null());
}

#[gpui::test]
async fn settings_escape_clears_filter_then_protects_a_pending_draft(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let writes = fs.write_count_for_path(path);
    change_vim(true, &mut view);
    view.simulate_input("#vim_mode");
    view.run_until_parked();
    view.simulate_keystrokes("escape");
    view.run_until_parked();
    assert!(!view.has_pending_prompt());
    preferences
        .update(&mut view, |settings, window, cx| {
            assert!(settings.search_bar.read(cx).is_empty(cx));
            assert!(
                settings
                    .search_bar
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
            assert!(settings.changes.dirty());
            settings.focus_and_scroll_to_nav_entry(settings.navbar_entry, window, cx);
        })
        .expect("clearing the active filter must leave the settings window open");
    let shortcut = if cfg!(target_os = "macos") {
        "cmd-,"
    } else {
        "ctrl-alt-s"
    };
    view.simulate_keystrokes(shortcut);
    view.run_until_parked();
    preferences
        .update(&mut view, |settings, window, cx| {
            assert!(
                settings
                    .search_bar
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        })
        .expect("settings shortcut keeps native preferences open");
    view.simulate_keystrokes("escape");
    view.run_until_parked();
    assert!(view.has_pending_prompt());
    view.simulate_prompt_answer("Cancel");
    view.run_until_parked();
    assert!(
        preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("draft survives cancellation")
    );
    assert_eq!(fs.write_count_for_path(path), writes);
}

fn settle(view: &mut VisualTestContext) {
    view.run_until_parked();
    for _ in 0..3 {
        view.update(|window, cx| window.simulate_next_frame(cx));
        view.run_until_parked();
    }
}

#[gpui::test]
async fn settings_number_input_blocks_invalid_values_and_stages_without_losing_focus(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let before = fs.write_count_for_path(path);
    view.simulate_input("#buffer_font_size");
    settle(&mut view);
    let edit = |view: &mut VisualTestContext, value: &str| {
        let number = view
            .debug_bounds("numeric_stepper_buffer_font_size")
            .expect("font size");
        view.simulate_click(number.center(), gpui::Modifiers::none());
        view.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        view.simulate_input(value);
        settle(view);
    };
    for value in ["NaN", "4", "123"] {
        edit(&mut view, value);
        preferences
            .read_with(&view, |settings, _| {
                assert_eq!(
                    settings
                        .changes
                        .invalid
                        .last()
                        .map(|input| input.text.as_str()),
                    Some(value)
                );
                assert!(settings.changes.dirty());
            })
            .expect("invalid draft");
        view.simulate_keystrokes(accept_key());
        settle(&mut view);
        assert_eq!(fs.write_count_for_path(path), before);
    }
    edit(&mut view, "17.5");
    preferences
        .update(&mut view, |settings, window, cx| {
            assert!(settings.changes.invalid.is_empty());
            assert_ne!(window.focused(cx), Some(settings.focus_handle.clone()));
            assert_eq!(
                settings
                    .changes
                    .content(&SettingsUiFile::User, cx)
                    .and_then(|content| content.theme.buffer_font_size)
                    .map(|size| size.0),
                Some(17.5)
            );
        })
        .expect("valid draft");
    assert_eq!(fs.write_count_for_path(path), before);
    view.simulate_keystrokes(apply_key());
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(path), before + 1);
    let saved = fs.load(path).await.expect("saved preferences");
    let saved =
        settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("saved settings");
    assert_eq!(saved["buffer_font_size"], 17.5);
}

#[gpui::test]
async fn settings_overrides_keep_inherited_variants_and_only_write_selected_fields(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let original = r#"{
        "theme": "Home",
        "icon_theme": "Personal",
        "telemetry":{"diagnostics":true,"metrics":false},
        "autosave":{"after_delay":{"milliseconds": 250}},
        "buffer_line_height":{"custom":1.5},
        "profiles":{"work":{"settings":{}}}
    }"#;
    let path = paths::settings_file();
    fs.insert_file(path, original.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(original, cx)
                .expect("user settings")
        })
    });
    settle(&mut view);
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    let work = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".to_owned(),
        base: settings::ProfileBase::User,
    });
    preferences
        .update(&mut view, |settings, window, cx| {
            setting::<settings::ThemeName>(settings, "theme").writer(preview.clone())(
                Some(settings::ThemeName("Alternate".into())),
                window,
                cx,
            )
            .expect("theme");
            setting::<settings::IconThemeName>(settings, "icon_theme$string")
                .writer(preview.clone())(
                Some(settings::IconThemeName("Different".into())),
                window,
                cx,
            )
            .expect("icon theme");
            setting::<bool>(settings, "telemetry.metrics").writer(preview)(Some(true), window, cx)
                .expect("metrics");
            setting::<settings::DelayMs>(settings, "autosave.after_delay.milliseconds")
                .writer(work.clone())(Some(settings::DelayMs(700)), window, cx)
            .expect("save delay");
            setting::<f32>(settings, "buffer_line_height").writer(work)(Some(1.8), window, cx)
                .expect("line height");
        })
        .expect("stage overrides");
    settle(&mut view);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let saved = fs.load(path).await.expect("preferences");
    let saved = settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("settings");
    assert_eq!(
        saved["preview"],
        serde_json::json!({"theme":"Alternate","icon_theme":"Different","telemetry":{"metrics":true}})
    );
    assert_eq!(
        saved["profiles"]["work"]["settings"]["autosave"],
        serde_json::json!({"after_delay":{"milliseconds":700}})
    );
    assert_eq!(
        saved["profiles"]["work"]["settings"]["buffer_line_height"],
        serde_json::json!({"custom":1.8})
    );
    assert_eq!(
        saved["telemetry"],
        serde_json::json!({"diagnostics":true,"metrics":false})
    );
    assert_eq!(saved["theme"], "Home");
    assert_eq!(saved["icon_theme"], "Personal");
}

#[gpui::test]
async fn settings_closed_project_can_discard_only_its_own_draft(cx: &mut TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust};
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let (fs, preferences, mut view) = user_editor(cx).await;
    let root = std::path::Path::new("/closed-root");
    fs.create_dir(root).await.expect("root");
    let project = preferences
        .read_with(&view, |settings, cx| {
            settings.active_project(cx).expect("owner")
        })
        .expect("settings");
    let worktree = project
        .update(&mut view, |project, cx| {
            project.create_worktree(root, true, cx)
        })
        .await
        .expect("worktree");
    let id = worktree.read_with(&view, |tree, _| tree.id());
    let scope = SettingsUiFile::Project((id, RelPath::empty_arc()));
    project.update(&mut view, |project, cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust store")
            .update(cx, |trust, cx| {
                trust.trust(
                    &project.worktree_store(),
                    [PathTrust::Worktree(id)].into_iter().collect(),
                    cx,
                )
            })
    });
    settle(&mut view);
    preferences
        .update(&mut view, |settings, window, cx| {
            settings.fetch_files(window, cx);
            assert!(settings.files.iter().any(|(file, _)| *file == scope));
            settings.stage(
                scope.clone(),
                |content, _| content.project.all_languages.defaults.tab_size = NonZeroU32::new(7),
                cx,
            );
        })
        .expect("project draft");
    change_vim(true, &mut view);
    project.update(&mut view, |project, cx| project.remove_worktree(id, cx));
    settle(&mut view);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    preferences
        .update(&mut view, |settings, window, cx| {
            assert_eq!(settings.current_file, scope);
            assert!(settings.changes.modified(&scope));
            assert!(settings.changes.modified(&SettingsUiFile::User));
            assert!(settings.changes.failed.is_some());
            settings.revert_scope(window, cx);
        })
        .expect("failed target stays reachable");
    settle(&mut view);
    preferences
        .read_with(&view, |settings, _| {
            assert!(!settings.files.iter().any(|(file, _)| *file == scope));
            assert!(settings.changes.modified(&SettingsUiFile::User));
            assert!(!settings.changes.modified(&scope));
            assert_eq!(settings.current_file, SettingsUiFile::User);
        })
        .expect("remaining draft");
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert!(!fs.is_file(&root.join(".zed/settings.json")).await);
    let text = fs
        .load(paths::settings_file())
        .await
        .expect("saved user settings");
    let json = settings::parse_json_with_comments::<serde_json::Value>(&text).expect("JSONC");
    assert_eq!(json["vim_mode"], true);
}

#[gpui::test]
async fn settings_profile_action_targets_original_workspace_without_opening_another(
    cx: &mut TestAppContext,
) {
    let (_, preferences, mut view) = user_editor(cx).await;
    let invoked = Rc::new(std::cell::Cell::new(0));
    preferences
        .update(&mut view, |settings, _, cx| {
            let invoked = invoked.clone();
            let source = settings.original_window.expect("original");
            source
                .update(cx, |multi, _, cx| {
                    multi.workspace().update(cx, |workspace, cx| {
                        workspace.register_action(
                            move |_, _: &zed_actions::settings_profile_selector::Toggle, _, _| {
                                invoked.set(invoked.get() + 1)
                            },
                        );
                        cx.notify();
                    })
                })
                .expect("workspace");
        })
        .expect("owner");
    settle(&mut view);
    change_vim(true, &mut view);
    let count = view.read(|cx| cx.windows().len());
    preferences
        .update(&mut view, |settings, window, cx| {
            let action = settings
                .pages
                .iter()
                .flat_map(|page| page.items.iter())
                .find_map(|item| match item {
                    SettingsPageItem::ActionLink(link)
                        if link.title.as_ref() == "Settings Profiles" =>
                    {
                        Some(link.on_click.clone())
                    }
                    _ => None,
                })
                .expect("profile selector");
            action(settings, window, cx);
        })
        .expect("open profiles");
    settle(&mut view);
    assert_eq!(invoked.get(), 1);
    assert_eq!(view.read(|cx| cx.windows().len()), count);
    assert!(
        preferences
            .read_with(&view, |settings, _| settings.changes.dirty())
            .expect("retain draft")
    );
}

#[gpui::test]
async fn settings_language_default_does_not_offer_reset_on_an_unmodified_language(
    cx: &mut TestAppContext,
) {
    let (_, preferences, mut view) = user_editor(cx).await;
    preferences
        .update(&mut view, |settings, _, cx| {
            let field = setting::<NonZeroU32>(settings, "languages.$(language).tab_size");
            let file = SettingsUiFile::User;
            settings.stage(
                file.clone(),
                |content, _| content.project.all_languages.defaults.tab_size = NonZeroU32::new(5),
                cx,
            );
            with_language(Some("Rust".into()), || {
                assert_eq!(
                    settings.changes.value(&file, field.pick, cx).1.copied(),
                    NonZeroU32::new(5)
                );
                assert!(
                    !field.explicit(&file, &settings.changes, cx),
                    "language defaults are inherited"
                );
                assert!(!field.modified(&file, &settings.changes, cx));
                settings.stage(
                    file.clone(),
                    |content, app| (field.write)(content, NonZeroU32::new(8), app),
                    cx,
                );
                assert!(field.explicit(&file, &settings.changes, cx));
                assert!(field.modified(&file, &settings.changes, cx));
            });
            assert_eq!(
                settings.changes.value(&file, field.pick, cx).1.copied(),
                NonZeroU32::new(5)
            );
        })
        .expect("settings");
}

#[gpui::test]
async fn setting_links_reach_the_named_language_and_keep_a_draft_on_return(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let before = fs.write_count_for_path(path);
    preferences
        .update(&mut view, |settings, window, cx| {
            let app = AppState::global(cx);
            for name in ["C++", "C#", "Visual Basic"] {
                app.languages
                    .register_test_language(language::LanguageConfig {
                        name: name.into(),
                        ..Default::default()
                    });
            }
            settings.rebuild_pages(window, cx);
        })
        .expect("languages");
    settle(&mut view);
    for (language, link) in [
        ("C++", "languages/C%2B%2B/tab_size"),
        ("C#", "languages/C%23/tab_size"),
        ("Visual Basic", "languages/Visual%20Basic/tab_size"),
    ] {
        view.update(|_, cx| {
            open_settings_editor_at_target(Some(link), Some(SettingsFileTarget::User), None, cx)
        });
        settle(&mut view);
        preferences
            .read_with(&view, |settings, _| {
                assert_eq!(settings.current_language().as_deref(), Some(language));
                assert_eq!(settings.sub_page_stack.len(), 1);
            })
            .expect("language page");
        let tab_size = view
            .debug_bounds("numeric_stepper_languages.$(language).tab_size")
            .expect("tab size in view");
        assert!(tab_size.top() >= px(0.) && tab_size.bottom() < px(680.));
        assert!(
            view.debug_bounds("settings-choice-languages.$(language).formatter")
                .is_none(),
            "only the requested setting should be visible"
        );
        if language == "C++" {
            view.simulate_mouse_move(tab_size.center(), None, gpui::Modifiers::none());
            settle(&mut view);
            let copy = view
                .debug_bounds("settings-link-languages/C%2B%2B/tab_size")
                .expect("language link");
            view.simulate_click(copy.center(), gpui::Modifiers::none());
            settle(&mut view);
            assert_eq!(
                view.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("luma://settings/languages/C%2B%2B/tab_size")
            );
            view.simulate_click(tab_size.center(), gpui::Modifiers::none());
            view.simulate_keystrokes(if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            });
            view.simulate_input("8");
            settle(&mut view);
        }
    }
    view.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-f escape"
    } else {
        "ctrl-f escape"
    });
    settle(&mut view);
    preferences
        .read_with(&view, |settings, cx| {
            assert!(settings.search_bar.read(cx).is_empty(cx));
            let languages = &settings
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("draft")
                .project
                .all_languages;
            assert_eq!(
                languages
                    .languages
                    .0
                    .get("C++")
                    .and_then(|language| language.tab_size),
                NonZeroU32::new(8)
            );
            assert!(!languages.languages.0.contains_key("C#"));
            assert!(!languages.languages.0.contains_key("Visual Basic"));
        })
        .expect("scope retained");
    assert_eq!(fs.write_count_for_path(path), before);
}

#[gpui::test]
async fn setting_links_normalize_groups_and_default_language_fields(cx: &mut TestAppContext) {
    let (_, preferences, mut view) = user_editor(cx).await;
    for (path, page) in [
        ("theme$", "Appearance"),
        ("theme.dark", "Appearance"),
        ("terminal.shell.args", "Terminal"),
        ("formatter", "Editor"),
        ("languages.$(language).formatter", "Editor"),
    ] {
        view.update(|_, cx| {
            open_settings_editor_at_target(Some(path), Some(SettingsFileTarget::User), None, cx)
        });
        settle(&mut view);
        preferences
            .read_with(&view, |settings, cx| {
                assert_eq!(settings.current_page().title, page, "{path}");
                assert!(
                    settings
                        .visible_page_items()
                        .any(|(_, item)| !matches!(item, SettingsPageItem::SectionHeader(_))),
                    "{path}"
                );
                assert!(
                    !settings.search_bar.read(cx).text(cx).contains('$'),
                    "{path}"
                );
            })
            .expect("settings");
    }
}

#[gpui::test]
async fn settings_semantic_tokens_do_not_change_other_languages(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let write = preferences
        .read_with(&view, |settings, _| {
            with_language(Some("Rust".into()), || {
                setting::<settings::SemanticTokens>(
                    settings,
                    "languages.$(language).semantic_tokens",
                )
                .writer(SettingsUiFile::User)
            })
        })
        .expect("token controls");
    view.update(|window, cx| {
        write(Some(settings::SemanticTokens::Combined), window, cx).expect("stage")
    });
    settle(&mut view);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let raw = fs.load(paths::settings_file()).await.expect("read");
    let result: serde_json::Value = settings::parse_json_with_comments(&raw).expect("parse");
    assert!(result.get("semantic_tokens").is_none());
    assert_eq!(
        result["languages"]["Rust"]["semantic_tokens"],
        serde_json::json!(settings::SemanticTokens::Combined)
    );
}

#[gpui::test]
async fn settings_error_locates_original_field_after_navigating_away(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let writes = fs.write_count_for_path(path);
    view.simulate_accessibility_activation();
    view.simulate_input("#buffer_font_size");
    settle(&mut view);
    let field = view
        .debug_bounds("numeric_stepper_buffer_font_size")
        .expect("font size field");
    view.simulate_click(field.center(), gpui::Modifiers::none());
    view.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    view.simulate_input("74");
    settle(&mut view);
    view.update(|_, cx| open_settings_editor_at_target(Some("vim_mode"), None, None, cx));
    settle(&mut view);
    assert!(
        view.debug_bounds("numeric_stepper_buffer_font_size")
            .is_none()
    );
    let locate = view
        .debug_bounds("locate-invalid-setting")
        .expect("locate action");
    view.simulate_click(locate.center(), gpui::Modifiers::none());
    settle(&mut view);
    assert!(
        view.debug_bounds("numeric_stepper_buffer_font_size")
            .is_some()
    );
    preferences
        .update(&mut view, |settings, window, cx| {
            assert!(settings.focus_handle.contains_focused(window, cx));
            assert_eq!(settings.current_page().title, "Appearance");
            assert_eq!(
                settings
                    .changes
                    .invalid
                    .last()
                    .map(|issue| issue.text.as_str()),
                Some("74")
            );
        })
        .expect("retained input");
    view.dispatch_action(workspace::CloseWindow);
    view.run_until_parked();
    assert!(view.has_pending_prompt());
    view.simulate_prompt_answer("Cancel");
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(path), writes);
}

#[gpui::test]
async fn settings_user_and_overrides_are_applied_as_one_file_or_not_at_all(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let source = r#"{
        // shared preferences
        "vim_mode":false,
        "profiles":{"work":{"settings":{"tab_size":4}}},
        "preview":{"auto_update":true}
    }"#;
    fs.insert_file(path, source.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(source, cx)
                .expect("user preferences")
        })
    });
    settle(&mut view);
    let profile = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".to_owned(),
        base: settings::ProfileBase::User,
    });
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    change_vim(true, &mut view);
    preferences
        .update(&mut view, |settings, _, cx| {
            settings.stage(
                preview.clone(),
                |content, _| content.auto_update = Some(false),
                cx,
            );
            settings.stage(
                profile.clone(),
                |content, _| content.project.all_languages.defaults.tab_size = NonZeroU32::new(8),
                cx,
            );
            assert_eq!(settings.changes.pending.len(), 3);
        })
        .expect("independent drafts");
    let external = source.replace("\"tab_size\":4", "\"tab_size\":6");
    fs.insert_file(path, external.as_bytes().to_vec()).await;
    let writes = fs.write_count_for_path(path);
    view.dispatch_action(AcceptSettings);
    settle(&mut view);
    assert_eq!(
        fs.write_count_for_path(path),
        writes,
        "a conflicting profile must not partially save personal or preview settings"
    );
    assert_eq!(fs.load(path).await.expect("unchanged file"), external);
    preferences
        .read_with(&view, |settings, _| {
            assert_eq!(settings.current_file, profile);
            assert_eq!(settings.changes.pending.len(), 3);
            assert!(settings.changes.failed.is_some());
        })
        .expect("drafts retained");
    let repaired = source.replace("shared preferences", "preserve this edit");
    fs.insert_file(path, repaired.as_bytes().to_vec()).await;
    let writes = fs.write_count_for_path(path);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert_eq!(
        fs.write_count_for_path(path),
        writes + 1,
        "one Apply, one physical file"
    );
    let saved = fs.load(path).await.expect("written");
    let actual: serde_json::Value =
        settings::parse_json_with_comments(&saved).expect("valid preferences");
    assert!(saved.contains("// preserve this edit"));
    assert_eq!(actual["vim_mode"], true);
    assert_eq!(actual["profiles"]["work"]["settings"]["tab_size"], 8);
    assert_eq!(actual["preview"]["auto_update"], false);
    preferences
        .read_with(&view, |settings, _| {
            assert!(!settings.changes.dirty());
            assert!(settings.changes.failed.is_none());
        })
        .expect("all scopes saved");
}

#[gpui::test]
async fn settings_reset_discards_only_preview_not_other_drafts_in_the_same_file(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let original =
        r#"{"vim_mode":false,"profiles":{"work":{"settings":{}}},"preview":{"auto_update":false}}"#;
    fs.insert_file(path, original.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(original, cx)
                .expect("user settings")
        })
    });
    settle(&mut view);
    let writes = fs.write_count_for_path(path);
    let work = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".to_owned(),
        base: settings::ProfileBase::User,
    });
    let preview = SettingsUiFile::Layer(UserSettingsLayer::Preview);
    preferences
        .update(&mut view, |settings, window, cx| {
            settings.stage(
                SettingsUiFile::User,
                |content, _| content.vim_mode = Some(true),
                cx,
            );
            settings.stage(
                preview.clone(),
                |content, _| content.auto_update = Some(true),
                cx,
            );
            settings.stage(
                work.clone(),
                |content, _| content.project.all_languages.defaults.tab_size = NonZeroU32::new(4),
                cx,
            );
            let index = settings
                .files
                .iter()
                .position(|(file, _)| *file == preview)
                .expect("preview");
            settings.change_file(index, window, cx);
            settings.revert_scope(window, cx);
        })
        .expect("reset");
    settle(&mut view);
    preferences
        .read_with(&view, |settings, _| {
            assert!(!settings.changes.modified(&preview));
            assert!(settings.changes.modified(&SettingsUiFile::User));
            assert!(settings.changes.modified(&work));
            assert_eq!(settings.changes.pending.len(), 2);
        })
        .expect("both other scopes retained");
    assert_eq!(fs.write_count_for_path(path), writes);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(path), writes + 1);
    let saved = fs.load(path).await.expect("file");
    let json = settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("settings");
    assert_eq!(json["vim_mode"], true);
    assert_eq!(json["preview"]["auto_update"], false);
    assert_eq!(json["profiles"]["work"]["settings"]["tab_size"], 4);
}

#[gpui::test]
async fn settings_inactive_profile_font_step_uses_displayed_layer_not_running_session(
    cx: &mut TestAppContext,
) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let raw =
        r#"{"agent_ui_font_size":14,"profiles":{"work":{"settings":{"agent_ui_font_size":24}}}}"#;
    fs.insert_file(path, raw.as_bytes().to_vec()).await;
    view.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(raw, cx).expect("fonts")
        })
    });
    settle(&mut view);
    let work = SettingsUiFile::Layer(UserSettingsLayer::Profile {
        name: "work".to_owned(),
        base: settings::ProfileBase::User,
    });
    preferences
        .update(&mut view, |settings, window, cx| {
            let index = settings
                .files
                .iter()
                .position(|(file, _)| *file == work)
                .expect("editable profile");
            settings.change_file(index, window, cx);
            open_settings_path("agent_ui_font_size", settings, window, cx);
        })
        .expect("profile");
    settle(&mut view);
    let field = view
        .debug_bounds("numeric_stepper_agent_ui_font_size")
        .expect("chat font");
    view.simulate_click(
        point(field.right() - px(9.), field.center().y),
        gpui::Modifiers::none(),
    );
    settle(&mut view);
    preferences
        .read_with(&view, |settings, cx| {
            assert_eq!(
                settings
                    .changes
                    .content(&work, cx)
                    .and_then(|content| content.theme.agent_ui_font_size),
                Some(settings::FontSize(25.))
            );
        })
        .expect("inactive profile font");
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let saved = fs.load(path).await.expect("saved");
    let json = settings::parse_json_with_comments::<serde_json::Value>(&saved).expect("jsonc");
    assert_eq!(json["agent_ui_font_size"], 14);
    assert_eq!(
        json["profiles"]["work"]["settings"]["agent_ui_font_size"].as_f64(),
        Some(25.)
    );
}

#[gpui::test]
async fn settings_quality_ranges_match_runtime_and_stage_typed_levels(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let before = fs.write_count_for_path(path);
    for (key, selector, low, high) in [
        (
            "code_quality.heap_mb",
            "numeric_stepper_code_quality.heap_mb",
            384,
            4096,
        ),
        (
            "code_quality.max_files",
            "numeric_stepper_code_quality.max_files",
            1,
            5000,
        ),
        (
            "code_quality.max_file_kb",
            "numeric_stepper_code_quality.max_file_kb",
            1,
            8192,
        ),
        (
            "code_quality.debounce_ms",
            "numeric_stepper_code_quality.debounce_ms",
            100,
            10000,
        ),
    ] {
        preferences
            .update(&mut view, |settings, window, cx| {
                open_settings_path(key, settings, window, cx)
            })
            .expect("quality");
        settle(&mut view);
        for (number, valid) in [
            (low - 1, false),
            (low, true),
            (high + 1, false),
            (high, true),
        ] {
            let stepper = view.debug_bounds(selector).expect("numeric control");
            view.simulate_click(stepper.center(), gpui::Modifiers::none());
            view.simulate_keystrokes(if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            });
            view.simulate_input(&number.to_string());
            settle(&mut view);
            preferences
                .read_with(&view, |settings, _| {
                    assert_eq!(
                        settings.changes.invalid.is_empty(),
                        valid,
                        "{key} at {number}"
                    )
                })
                .expect("validation");
        }
    }
    for (key, selector) in [
        (
            "code_quality.minimum_severity",
            "quality-level-code_quality.minimum_severity",
        ),
        (
            "code_quality.log_level",
            "quality-level-code_quality.log_level",
        ),
    ] {
        preferences
            .update(&mut view, |settings, window, cx| {
                open_settings_path(key, settings, window, cx)
            })
            .expect("level");
        settle(&mut view);
        let selector = view.debug_bounds(selector).expect("dropdown");
        view.simulate_click(selector.center(), gpui::Modifiers::none());
        settle(&mut view);
        view.simulate_keystrokes("end enter");
        settle(&mut view);
    }
    assert_eq!(fs.write_count_for_path(path), before);
    view.dispatch_action(ApplySettings);
    settle(&mut view);
    let text = fs.load(path).await.expect("file");
    let json = settings::parse_json_with_comments::<serde_json::Value>(&text).expect("settings");
    assert_eq!(
        json["code_quality"],
        serde_json::json!({"heap_mb":4096,"max_files":5000,"max_file_kb":8192,"debounce_ms":10000,"minimum_severity":"BLOCKER","log_level":"debug"})
    );
    assert_eq!(fs.write_count_for_path(path), before + 1);
}

#[gpui::test]
async fn settings_chat_width_controls_follow_unapplied_choices(cx: &mut TestAppContext) {
    let (fs, preferences, mut view) = user_editor(cx).await;
    let path = paths::settings_file();
    let writes = fs.write_count_for_path(path);
    view.simulate_resize(gpui::size(px(1000.), px(1240.)));
    preferences
        .update(&mut view, |settings, window, cx| {
            open_settings_path(
                agent_settings::CHAT_APPEARANCE_SETTINGS_PATH,
                settings,
                window,
                cx,
            )
        })
        .expect("chat appearance");
    settle(&mut view);
    for fixed in [false, true, false] {
        preferences
            .update(&mut view, |settings, _, cx| {
                settings.stage(
                    SettingsUiFile::User,
                    |content, _| {
                        let agent = content.agent.get_or_insert_default();
                        agent.limit_content_width = Some(!fixed);
                        agent.flexible = Some(!fixed);
                    },
                    cx,
                )
            })
            .expect("panel draft");
        settle(&mut view);
        assert_eq!(
            view.debug_bounds("numeric_stepper_agent.max_content_width")
                .is_some(),
            !fixed,
            "conversation width"
        );
        assert_eq!(
            view.debug_bounds("numeric_stepper_agent.default_width")
                .is_some(),
            fixed,
            "fixed panel width"
        );
    }
    assert_eq!(fs.write_count_for_path(path), writes);
}
