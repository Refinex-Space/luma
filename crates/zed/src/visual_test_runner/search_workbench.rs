use super::*;
use anyhow::ensure;
use editor::Editor;
use project::trusted_worktrees;
use serde_json::json;
use std::{env, fs};
use theme::ActiveTheme as _;

const LIBRARY: &str = r#"pub struct Inventory {
    available: u32,
    reserved: u32,
}

impl Inventory {
    pub fn reserve(&mut self, quantity: u32) -> bool {
        if self.available < quantity {
            return false;
        }
        self.available -= quantity;
        self.reserved += quantity;
        true
    }

    pub fn release(&mut self, quantity: u32) {
        self.available += quantity;
        self.reserved -= quantity;
    }
}
"#;

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && ["dark", "light", "compact"]
                .iter()
                .any(|dir| output.ends_with(dir)),
        "Expected a light, dark or compact output directory"
    );
    fs::create_dir_all(output)?;
    let sandbox = tempfile::Builder::new().prefix("luma-search-").tempdir()?;
    let home = sandbox.path().canonicalize()?;
    let root = home.join("warehouse");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(root.join("src/inventory.rs"), LIBRARY)?;
    fs::write(
        root.join("tests/inventory_test.rs"),
        "use warehouse::Inventory;\n\nfn check(stock: Inventory) {\n    assert!(stock.available > 0);\n}\n",
    )?;
    fs::write(
        root.join("src/summary.rs"),
        "pub fn summary(available: u32) -> String {\n    format!(\"{available} units\")\n}\n",
    )?;
    fs::write(
        root.join("README.txt"),
        "Warehouse\n\nInventory tracks available and reserved stock.\n",
    )?;
    // SAFETY: the runner sets its private directories before GPUI starts any thread.
    unsafe {
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        env::set_var("GIT_ALLOW_PROTOCOL", "file");
    }
    ensure!(
        paths::settings_file().starts_with(&home) && paths::data_dir().starts_with(&home),
        "Expected isolated search settings"
    );
    ui::i18n::init(if output.ends_with("dark") {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    run_visual_tests(root, false)
}

fn settle(cx: &mut VisualTestAppContext) {
    for _ in 0..12 {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(6));
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let (width, height) = if compact { (700., 584.) } else { (1300., 860.) };
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme": theme, "ui_language": if ui::is_chinese() {"zh-CN"} else {"en"},
        "git": {"auto_fetch":{"enabled":false}},
        "project_panel":{"default_width":228, "auto_reveal_entries":false},
        "maven":{"auto_import":false,"offline":true},
        "title_bar":{"show_sign_in":false}, "code_quality":{"automatic":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    app_state.languages.add(language::rust_lang());
    app_state.languages.add(Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "regex".into(),
            ..Default::default()
        },
        None,
    )));
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
        project_symbols::init_with_search(cx, Some(|| Box::new(zed_actions::search::FindSymbol)));
        cx.bind_keys(settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?);
        Ok(())
    })?;
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let path = spring::wait_for(cx, 10, "search fixture", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join("src/inventory.rs"), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(height)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(workspace.downgrade(), context))?;
    let (bar, open) = handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let bar = cx.new(|cx| {
                search::BufferSearchBar::new(
                    Some(workspace.project().read(cx).languages().clone()),
                    window,
                    cx,
                )
            });
            let toolbar = workspace.active_pane().read(cx).toolbar().clone();
            toolbar.update(cx, |toolbar, cx| toolbar.add_item(bar.clone(), window, cx));
            search::find_panel::add_to_workspace(workspace, window, cx);
            workspace.add_panel(panel, window, cx);
            if !compact {
                workspace.open_panel::<ProjectPanel>(window, cx);
            }
            (bar, workspace.open_path(path, None, true, window, cx))
        })
    })?;
    cx.foreground_executor.block_test(open)?;
    let shot = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        settle(cx);
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let press = |keys: &str, cx: &mut VisualTestAppContext| {
        cx.simulate_keystrokes(handle.into(), keys);
        settle(cx);
    };
    let input = |text: &str, cx: &mut VisualTestAppContext| {
        cx.simulate_input(handle.into(), text);
        settle(cx);
    };
    let modal = |cx: &mut VisualTestAppContext| {
        handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })
    };
    shot("01-editor", cx)?;
    press("cmd-t", cx);
    ensure!(
        modal(cx)?,
        "Project symbols shortcut did not open the unified search"
    );
    input("summary", cx);
    shot("01-symbols", cx)?;
    press("alt-p", cx);
    shot("01-symbol-preview", cx)?;
    press("enter", cx);
    let destination = workspace.read_with(cx, |workspace, cx| workspace.active_project_path(cx));
    ensure!(
        destination.is_some_and(|path| path.path.as_unix_str() == "src/summary.rs"),
        "Did not navigate to the unopened symbol"
    );
    shot("01-symbol-jump", cx)?;
    press("cmd-w", cx);
    cx.dispatch_action(handle.into(), zed_actions::search::FindClass);
    input("Inv", cx);
    shot("01-classes", cx)?;
    press("escape", cx);
    cx.simulate_click(
        handle.into(),
        point(px(width - 47.), px(17.)),
        Modifiers::none(),
    );
    shot("01a-title-search", cx)?;
    ensure!(modal(cx)?, "Title bar search button did not open");
    press("escape", cx);
    cx.dispatch_action(handle.into(), zed_actions::search::ToggleFindPanel);
    shot("01b-find-panel", cx)?;
    press("escape", cx);
    press("shift shift", cx);
    ensure!(modal(cx)?, "Double Shift did not open Search Everywhere");
    shot("02-recent", cx)?;
    input("inventory", cx);
    shot("03-everywhere", cx)?;
    press("tab tab", cx);
    shot("04-files", cx)?;
    press("tab tab", cx);
    press("cmd-a", cx);
    input("find", cx);
    shot("05-actions", cx)?;
    press("escape", cx);
    ensure!(!modal(cx)?, "Search Everywhere did not dismiss");
    press("cmd-f cmd-a", cx);
    input("available", cx);
    ensure!(
        bar.read_with(cx, |bar, cx| !bar.is_dismissed()
            && bar.query(cx) == "available"),
        "Find bar lost focus"
    );
    shot("06-find", cx)?;
    press("cmd-r", cx);
    input("remaining", cx);
    shot("07-replace", cx)?;
    press("escape", cx);
    press("cmd-shift-f cmd-a", cx);
    ensure!(modal(cx)?, "Find in Files did not open");
    input("available", cx);
    press("down", cx);
    shot("08-find-files", cx)?;
    press("cmd-a", cx);
    input("nowhere", cx);
    shot("08a-empty", cx)?;
    press("cmd-a alt-x", cx);
    input("(", cx);
    shot("08b-invalid", cx)?;
    press("alt-x cmd-a", cx);
    input("available", cx);
    press("down", cx);
    press("cmd-shift-r tab", cx);
    input("remaining", cx);
    press("alt-delete down", cx);
    shot("09-replace-files", cx)?;
    press("alt-shift-enter", cx);
    shot("10-confirm", cx)?;
    press("escape", cx);
    ensure!(modal(cx)?, "Escape should cancel confirmation first");
    press("alt-shift-enter", cx);
    press("alt-shift-enter", cx);
    ensure!(
        modal(cx)?,
        "Repeating the shortcut must not confirm the batch"
    );
    press("enter", cx);
    shot("11-replaced", cx)?;
    ensure!(!modal(cx)?, "Replacement did not complete");
    let results = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("Expected a result editor")?;
    ensure!(
        results.read_with(cx, |editor, cx| editor.text(cx).contains("remaining")),
        "Missing replacement"
    );
    press("cmd-z", cx);
    ensure!(
        !results.read_with(cx, |editor, cx| editor.text(cx).contains("remaining")),
        "Undo failed"
    );
    shot("12-undo", cx)?;
    press("cmd-shift-f cmd-a", cx);
    input("reserved", cx);
    press("cmd-enter", cx);
    ensure!(!modal(cx)?, "Find in Files did not hand off results");
    shot("13-find-panel", cx)?;
    press("down down enter", cx);
    let selected = workspace.read_with(cx, |workspace, cx| {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let selection = editor.selections.newest_anchor();
        let selected: String = snapshot
            .text_for_range(selection.start..selection.end)
            .collect();
        Some((
            workspace
                .active_project_path(cx)?
                .path
                .as_unix_str()
                .to_owned(),
            selected,
        ))
    });
    ensure!(
        selected == Some(("src/inventory.rs".into(), "reserved".into())),
        "Expected the exact occurrence in the source editor"
    );
    shot("14-jump", cx)?;
    cx.background_executor.forbid_parking();
    Ok(())
}
