use super::*;
use anyhow::ensure;
use gpui::{AnyWindowHandle, KeybindingKeystroke};
use keymap_editor::{KeymapTestState, keystroke_input::KeystrokeInput};
use serde_json::json;
use settings::{KeybindSource, KeymapFile, KeymapFileLoadResult};
use theme::ActiveTheme as _;

const ACTION: &str = "editor::ToggleBreakpoint";
const DEFAULT: &str = "cmd-f8";
const PERSONAL: &str = r#"[
    // A second binding must survive cancelling an edit of the default.
    {"context":"Editor && mode == full","bindings":{"ctrl-alt-f10":"editor::ToggleBreakpoint"}}
]"#;

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("keymap-dark") || output.ends_with("keymap-light")
}

fn options(width: f32, height: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(width), px(height)),
        })),
        show: false,
        focus: false,
        ..Default::default()
    }
}

fn settle(handle: AnyWindowHandle, cx: &mut VisualTestAppContext) -> Result<()> {
    cx.run_until_parked();
    cx.advance_clock(Duration::from_millis(350));
    for _ in 0..3 {
        cx.update_window(handle, |_, window, cx| {
            ensure!(
                !window.is_window_active(),
                "Keymap preview took foreground focus"
            );
            window.simulate_next_frame(cx);
            window.refresh();
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
    }
    Ok(())
}

fn capture(
    handle: AnyWindowHandle,
    directory: &Path,
    name: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    cx.update_window(handle, |_, window, cx| {
        ensure!(
            !window.is_window_active() && window.focused(cx).is_some(),
            "Lost keyboard focus at {name}"
        );
        println!("Frame {name} {:?} active=false", window.viewport_size());
        anyhow::Ok(())
    })??;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    cx.capture_screenshot(handle)?
        .write_to(&mut file, image::ImageFormat::Png)?;
    file.persist(directory.join(format!("{name}.png")))?;
    Ok(())
}

fn state(
    handle: WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestAppContext,
) -> Result<KeymapTestState> {
    handle.update(cx, |multi, window, cx| {
        let state = keymap_editor::test_state(multi.workspace().read(cx), cx)
            .context("The originating project did not open the Keymap Editor")?;
        let focus = window.context_stack();
        let expected = if state.editing.is_some() {
            "KeybindEditorModal"
        } else {
            "KeymapEditor"
        };
        ensure!(
            focus.iter().any(|context| context.contains(expected)),
            "Focus left {expected}"
        );
        ensure!(
            state.rows.iter().all(|(action, source)| {
                !matches!(
                    *action,
                    "zed::ToggleBaseKeymapSelector"
                        | "zed::ImportVsCodeSettings"
                        | "zed::ImportCursorSettings"
                ) && matches!(
                    source,
                    None | Some(KeybindSource::Default | KeybindSource::User)
                )
            }),
            "Unexpected preset action or source in the keymap"
        );
        Ok(state)
    })?
}

fn one_key(keys: &[KeybindingKeystroke], target: &'static str) -> bool {
    matches!(keys, [key] if gpui::Keystroke::parse(target).is_ok_and(|expected| key.key() == expected.key && key.modifiers() == &expected.modifiers))
}

fn exercise(
    handle: WindowHandle<MultiWorkspace>,
    preferences: WindowHandle<SettingsWindow>,
    directory: &Path,
    narrow: bool,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    settle(preferences.into(), cx)?;
    cx.simulate_keystrokes(preferences.into(), "cmd-shift-e");
    settle(preferences.into(), cx)?;
    capture(preferences.into(), directory, "00-navigation", cx)?;
    // Arrow navigation opens the category directly. PageDown only changes
    // focus, whose notification GPUI suppresses in inactive windows.
    for _ in 0..2 {
        cx.simulate_keystrokes(preferences.into(), "down");
        settle(preferences.into(), cx)?;
    }
    capture(preferences.into(), directory, "01-settings", cx)?;
    let (items, row) = preferences
        .read_with(cx, |view, _| view.test_keymap_items())?
        .context("Keymap page or its Open Keymap button was not visible")?;
    ensure!(
        items
            == [
                "Keybindings",
                "Open Keymap",
                "Modal Editing",
                "vim_mode",
                "helix_mode"
            ],
        "Unexpected keymap settings: {items:?}"
    );
    let inputs = Rc::new(std::cell::RefCell::new(Vec::new()));
    let _observe = cx.update(|cx| {
        let inputs = inputs.clone();
        cx.observe_new(move |_: &mut KeystrokeInput, _, cx| {
            inputs.borrow_mut().push(cx.weak_entity());
        })
    });
    // The action row has extra bottom padding before the next section.
    let button = point(row.right() - px(78.), row.center().y - px(12.));
    cx.simulate_click(preferences.into(), button, Modifiers::none());
    settle(handle.into(), cx)?;
    capture(handle.into(), directory, "02-keymap", cx)?;
    ensure!(
        preferences.read_with(cx, |_, _| ()).is_err(),
        "Open Keymap did not dismiss settings at {button:?}"
    );
    let initial = state(handle, cx)?;
    ensure!(initial.compact == narrow && !initial.rows.is_empty() && initial.query.is_empty());

    let press = |keys, cx: &mut VisualTestAppContext| {
        cx.simulate_keystrokes(handle.into(), keys);
        settle(handle.into(), cx)
    };
    let search = |query: &'static str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.simulate_input(handle.into(), query);
        settle(handle.into(), cx)?;
        let named = state(handle, cx)?;
        ensure!(
            named.query == query && named.keys.is_empty() && named.rows.len() < initial.rows.len(),
            "Action query did not filter results"
        );
        for source in [KeybindSource::User, KeybindSource::Default] {
            ensure!(
                named.rows.contains(&(ACTION, Some(source))),
                "Missing {source:?} breakpoint action"
            );
        }
        Ok(())
    };
    search("toggle breakpoint", cx)?;
    if ui::is_chinese() {
        press("cmd-a backspace", cx)?;
        ensure!(state(handle, cx)?.query.is_empty());
        search("切换断点", cx)?;
        println!("Verified English and Chinese action search for both shortcut sources");
    }
    capture(handle.into(), directory, "03-action", cx)?;

    let record = |keys: &'static str, cx: &mut VisualTestAppContext| {
        handle.update(cx, |_, window, cx| {
            let input = inputs
                .borrow()
                .iter()
                .filter_map(|weak| weak.upgrade())
                .find(|input| input.focus_handle(cx).contains_focused(window, cx))
                .context("Missing focused shortcut recorder")?;
            for key in keys.split_whitespace() {
                let key = gpui::Keystroke::parse(key)?;
                ensure!(
                    input.update(cx, |input, cx| input
                        .replay_test_keystroke(&key, window, cx)),
                    "Expected inactive, logically focused recorder"
                );
            }
            anyhow::Ok(())
        })??;
        settle(handle.into(), cx)
    };
    println!(
        "Synthetic shortcut input via the focused inactive recorder; other keys via GPUI dispatch"
    );
    press("cmd-a backspace", cx)?;
    press("cmd-alt-f", cx)?;
    record(DEFAULT, cx)?;
    capture(handle.into(), directory, "04-shortcut", cx)?;
    let matches = state(handle, cx)?;
    ensure!(
        matches.query.is_empty() && one_key(&matches.keys, DEFAULT),
        "Wrong recorded shortcut"
    );
    let index = matches
        .rows
        .iter()
        .position(|row| *row == (ACTION, Some(KeybindSource::Default)))
        .context("Default breakpoint shortcut is not discoverable")?;
    ensure!(!matches.rows.contains(&(ACTION, Some(KeybindSource::User))));

    // Three Esc presses finish capture. A subsequent Esc dismisses the dialog.
    record("escape escape escape", cx)?;
    for _ in 0..=index {
        press("down", cx)?;
    }
    ensure!(
        state(handle, cx)?.selected == Some(ACTION),
        "Wrong shortcut row selected"
    );
    press("enter", cx)?;
    capture(handle.into(), directory, "05-edit", cx)?;
    let editing = state(handle, cx)?;
    ensure!(
        editing.editing == Some(ACTION) && one_key(&editing.draft, DEFAULT),
        "Wrong binding in the dialog"
    );
    press("enter", cx)?;
    record("ctrl-alt-f11 escape escape escape", cx)?;
    capture(handle.into(), directory, "06-draft", cx)?;
    let draft = state(handle, cx)?;
    ensure!(
        draft.editing == Some(ACTION) && one_key(&draft.draft, "ctrl-alt-f11"),
        "Draft missing"
    );
    press("escape", cx)?;
    cx.advance_clock(Duration::from_millis(1100));
    settle(handle.into(), cx)?;
    capture(handle.into(), directory, "07-cancelled", cx)?;
    let restored = state(handle, cx)?;
    ensure!(
        restored.editing.is_none()
            && restored.selected == Some(ACTION)
            && restored.keys == matches.keys
            && restored.rows == matches.rows,
        "Cancelling changed the shortcut results"
    );
    Ok(())
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(
        requested(output) && app.fs.is_fake(),
        "Expected an isolated keymap preview"
    );
    let theme = if output.ends_with("keymap-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    ensure!(output.parent().is_some_and(|path| path.ends_with(locale)));
    let settings = json!({
        "theme":theme,"ui_language":locale,"base_keymap":"VSCode","autosave":"off",
        "git":{"auto_fetch":{"enabled":false}},"code_quality":{"automatic":false},
        "load_direnv":"disabled","title_bar":{"show_sign_in":false}
    })
    .to_string();
    let fs = app.fs.as_fake();
    cx.foreground_executor
        .block_test(app.fs.create_dir(paths::config_dir()))?;
    let files = [
        (paths::settings_file().as_path(), settings.as_str()),
        (paths::keymap_file().as_path(), PERSONAL),
    ];
    for (path, contents) in files {
        cx.foreground_executor
            .block_test(fs.insert_file(path, contents.as_bytes().to_vec()));
    }
    let before = files.map(|(path, _)| fs.write_count_for_path(path));
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings, cx).result()
    })?;
    let personal = cx
        .foreground_executor
        .block_test(app.fs.load(paths::keymap_file()))?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        app.languages.add(language::json_lang());
        app.languages.add(language::keybinding_context_lang());
        cx.clear_key_bindings();
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let bindings = KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            cx.bind_keys(
                bindings
                    .into_iter()
                    .map(|binding| binding.with_meta(KeybindSource::Default.meta())),
            );
        }
        let KeymapFileLoadResult::Success { key_bindings } = KeymapFile::load(&personal, cx) else {
            anyhow::bail!("Personal shortcut fixture did not load")
        };
        cx.bind_keys(
            key_bindings
                .into_iter()
                .map(|binding| binding.with_meta(KeybindSource::User.meta())),
        );
        Ok(())
    })?;

    for (view, width, height) in [("wide", 1120., 760.), ("narrow", 626., 680.)] {
        let directory = output.join(view);
        std::fs::create_dir_all(&directory)?;
        let project = cx.update(|cx| {
            Project::local(
                app.client.clone(),
                app.managed_resources.clone(),
                app.user_store.clone(),
                app.languages.clone(),
                app.fs.clone(),
                Some(Default::default()),
                project::LocalProjectFlags {
                    init_worktree_trust: false,
                    watch_global_configs: false,
                },
                cx,
            )
        });
        let handle = open_visual_window(cx, options(width, height), {
            let app = app.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            }
        })?;
        settle(handle.into(), cx)?;
        let preferences = open_visual_window(cx, options(width, height), move |window, cx| {
            cx.new(|cx| SettingsWindow::test_with_workspace(Some(handle), window, cx))
        })?;
        let result = exercise(handle, preferences, &directory, view == "narrow", cx);
        if cx.read(|cx| cx.windows().contains(&preferences.into())) {
            preferences.update(cx, |_, window, _| window.remove_window())?;
        }
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        result.with_context(|| format!("Keymap {locale}/{theme}/{view}"))?;
        ensure!(
            before == files.map(|(path, _)| fs.write_count_for_path(path)),
            "Cancelled edit wrote settings"
        );
        for (path, contents) in files {
            ensure!(cx.foreground_executor.block_test(app.fs.load(path))? == contents);
        }
        println!("Verified {locale}/{theme}/{view} keymap search and cancellation without writes");
    }
    Ok(())
}
