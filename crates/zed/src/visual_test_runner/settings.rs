use super::*;
use anyhow::ensure;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::{Value, json};
use settings::{KeybindSource, KeymapFile, SettingsStore, parse_json_with_comments};
use theme::ActiveTheme as _;

const GUIDES: &str = "show_wrap_guides";
const INVALID: &str = r#"{"show_wrap_guides": "#;
const LOCAL: &str = "// Project formatting\n{\"tab_size\": 2, \"show_wrap_guides\": false}\n";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("settings-dark") || output.ends_with("settings-light")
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

#[derive(Clone, Copy)]
enum Footer {
    Reset,
    Apply,
    Cancel,
}

#[derive(Clone, Copy)]
enum Guides {
    Saved(bool),
    Draft(bool),
    OtherDraft,
    Failed,
}

struct Replay {
    workspace: WindowHandle<MultiWorkspace>,
    window: WindowHandle<SettingsWindow>,
    directory: PathBuf,
    fs: Arc<fs::FakeFs>,
    project_file: PathBuf,
}

impl Replay {
    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(350));
        for _ in 0..3 {
            // Navigation schedules a SettingsWindow update on the next frame.
            // Dispatch the frame without holding a mutable lease on its root.
            cx.update_window(self.window.into(), |_, window, cx| {
                ensure!(!window.is_window_active(), "Settings acquired OS focus");
                window.simulate_next_frame(cx);
                window.refresh();
                anyhow::Ok(())
            })??;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn keys(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.window.into(), keys);
        self.settle(cx)
    }

    fn search(
        &self,
        query: &str,
        page: &str,
        path: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.keys("cmd-f", cx)?;
        self.keys("cmd-a backspace", cx)?;
        cx.simulate_input(self.window.into(), query);
        self.settle(cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.search_focused
                    && state.query == query
                    && state.page == page
                    && view.test_setting_row(path).is_some(),
                "Expected visible {page}/{path} after {query:?}, got {state:?}"
            );
            Ok(())
        })?
    }

    fn toggle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.click_row(GUIDES, 18., cx)
    }

    fn click_row(&self, path: &str, offset: f32, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.window.update(cx, |view, window, _| {
            let (row, last) = view
                .test_setting_row(path)
                .with_context(|| format!("Setting row {path}"))?;
            // The horizontal inset is 2rem. A section's last row has an
            // extra 1.5rem below the control, outside the switch hit target.
            let rem = window.rem_size();
            let center = point(
                row.right() - rem * 2. - px(offset),
                row.center().y - if last { rem * 0.75 } else { px(0.) },
            );
            ensure!(row.contains(&center), "Control outside its row");
            anyhow::Ok(center)
        })??;
        cx.simulate_click(self.window.into(), target, Modifiers::none());
        self.settle(cx)
    }

    fn click(&self, button: Footer, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.window.update(cx, |_, window, _| {
            let viewport = window.viewport_size();
            let rem = window.rem_size();
            // The bottom row has 1rem insets and 0.5rem gaps between 78px buttons.
            let ok = viewport.width - rem - px(39.);
            let step = px(78.) + rem * 0.5;
            let x = match button {
                Footer::Reset => rem + px(23.),
                Footer::Apply => ok - step,
                Footer::Cancel => ok - step * 2.,
            };
            point(x, viewport.height - rem * 0.5 - px(11.))
        })?;
        cx.simulate_click(self.window.into(), target, Modifiers::none());
        if matches!(button, Footer::Cancel) {
            self.assert_closed(cx)
        } else {
            self.settle(cx)
        }
    }

    fn project_scope(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.keys("ctrl-2", cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.project_focused,
                "Project scope not focused: {state:?}"
            );
            anyhow::Ok(())
        })??;
        // GPUI activates focused buttons on key-up. The keystroke simulator
        // alone dispatches only key-down.
        let keystroke = gpui::Keystroke::parse("space")?;
        cx.dispatch_keystroke(self.window.into(), keystroke.clone());
        cx.simulate_event(self.window.into(), gpui::KeyUpEvent { keystroke });
        self.settle(cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.scope.as_deref() == Some(name) && view.test_setting_row(GUIDES).is_some(),
                "Project {name} did not open with the same setting: {state:?}"
            );
            Ok(())
        })?
    }

    fn assert_closed(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        ensure!(
            self.window.read_with(cx, |_, _| ()).is_err(),
            "Settings stayed open"
        );
        self.workspace.update(cx, |_, window, _| {
            ensure!(!window.is_window_active(), "Workspace acquired OS focus");
            Ok(())
        })?
    }

    fn capture(
        &self,
        name: &str,
        scope: &str,
        guides: Guides,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let (value, saved, failed) = match guides {
            Guides::Saved(value) => (value, value, false),
            Guides::Draft(value) => (value, !value, false),
            Guides::OtherDraft => (false, false, false),
            Guides::Failed => (false, true, true),
        };
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                !window.is_window_active()
                    && window.focused(cx).is_some()
                    && window.context_stack().iter().any(|context| [
                        "SettingsWindow",
                        "SettingsChoice",
                        "SettingsCollection",
                        "SettingsMap",
                        "menu"
                    ]
                    .iter()
                    .any(|name| context.contains(name))),
                "Settings focus lost at {name}"
            );
            ensure!(
                state.scope.as_deref() == Some(scope)
                    && !state.saving
                    && state.dirty == (value != saved || matches!(guides, Guides::OtherDraft))
                    && state.guides == Some(value)
                    && state.saved_guides == Some(saved)
                    && state.error
                        == failed.then(|| ui::t("Fix the invalid settings file and try again.")),
                "Incorrect settings state at {name}: {state:?}"
            );
            if window.is_a11y_active() {
                let tree: Value = serde_json::from_str(
                    &window
                        .debug_a11y_tree_json()
                        .context("Settings accessibility tree")?,
                )?;
                let nodes = tree["nodes"].as_object().context("Accessibility nodes")?;
                let has = |role: &str, label: &str| {
                    nodes
                        .values()
                        .any(|node| node["aria"]["role"] == role && node["aria"]["label"] == label)
                };
                ensure!(
                    has("SearchInput", ui::t("Search Settings")),
                    "Missing search at {name}"
                );
                ensure!(has(
                    "Button",
                    if failed {
                        ui::t("Retry")
                    } else {
                        ui::t("Apply")
                    }
                ));
                if view.test_setting_row(GUIDES).is_some() {
                    ensure!(has("Switch", ui::t("Show Wrap Guides")));
                }
                if let Some(reason) = state.error {
                    ensure!(has("Alert", &format!("{scope} · {reason}")));
                }
            }
            println!("Frame {name} {:?} active=false", window.viewport_size());
            anyhow::Ok(())
        })??;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        cx.capture_screenshot(self.window.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.directory.join(format!("{name}.png")))?;
        Ok(())
    }

    fn check_popup(&self, expected: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.window.update(cx, |_, window, _| {
            ensure!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains(expected)),
                "Expected {expected} control, got {:?}",
                window.context_stack()
            );
            Ok(())
        })?
    }

    fn edit_controls(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let user = ui::t("User");
        let before = self.writes();
        self.search("#wrap_guides", "Appearance", "wrap_guides", cx)?;
        self.click_row("wrap_guides", 24., cx)?;
        self.check_popup("SettingsCollection", cx)?;
        cx.simulate_input(self.window.into(), "0");
        self.keys("enter", cx)?;
        self.check_popup("SettingsCollection", cx)?;
        self.capture("14-invalid-guide", user, Guides::Saved(false), cx)?;
        self.keys("cmd-a", cx)?;
        cx.simulate_input(self.window.into(), "96");
        self.keys("enter", cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(state.columns == [96], "Edited columns: {state:?}");
            anyhow::Ok(())
        })??;
        self.capture("15-guide-draft", user, Guides::OtherDraft, cx)?;
        self.click(Footer::Reset, cx)?;
        for (name, page, path, panel) in [
            (
                "16-terminal-line",
                "Terminal",
                "terminal.line_height",
                "SettingsChoice",
            ),
            (
                "17-terminal-environment",
                "Terminal",
                "terminal.detect_venv",
                "SettingsChoice",
            ),
            (
                "18-format-chain",
                "Editor",
                "languages.$(language).formatter",
                "SettingsChoice",
            ),
            (
                "19-modifiers",
                "Editor",
                "languages.$(language).inlay_hints.toggle_on_modifiers_press",
                "SettingsChoice",
            ),
            (
                "20-associations",
                "Languages & Tools",
                "file_types",
                "SettingsMap",
            ),
            (
                "21-checks",
                "Languages & Tools",
                "code_quality.rules",
                "SettingsMap",
            ),
            ("22-masked", "Terminal", "terminal.env", "SettingsMap"),
        ] {
            let key = path.strip_prefix("languages.$(language).").unwrap_or(path);
            self.search(&format!("#{key}"), page, path, cx)?;
            self.click_row(path, if panel == "SettingsChoice" { 73. } else { 25. }, cx)?;
            self.check_popup(panel, cx)?;
            if panel == "SettingsMap" {
                self.check_popup("Editor", cx)?;
            }
            if path == "terminal.env" {
                cx.simulate_input(self.window.into(), "SAMPLE_MODE");
                self.keys("tab", cx)?;
                self.window.update(cx, |_, window, _| {
                    ensure!(
                        !window
                            .context_stack()
                            .iter()
                            .any(|context| context.contains("Editor")),
                        "Tab stayed on the variable name"
                    );
                    anyhow::Ok(())
                })??;
                cx.simulate_input(self.window.into(), "synthetic");
                self.settle(cx)?;
            }
            if path == "code_quality.rules" {
                cx.simulate_input(self.window.into(), "java:S106");
                self.settle(cx)?;
            }
            self.capture(name, user, Guides::Saved(false), cx)?;
            if panel == "SettingsMap" && path != "file_types" {
                self.keys("enter", cx)?;
                self.window.update(cx, |view, _, cx| {
                    let staged = if path == "code_quality.rules" {
                        view.test_quality_rule("java:S106", cx)
                    } else {
                        view.test_terminal_variable("SAMPLE_MODE", "synthetic", cx)
                    };
                    ensure!(staged, "The expected entry was not staged at {name}");
                    anyhow::Ok(())
                })??;
                self.click(Footer::Reset, cx)?;
            } else {
                self.keys("escape", cx)?;
            }
            self.window.update(cx, |_, window, _| {
                ensure!(
                    !window
                        .context_stack()
                        .iter()
                        .any(|context| context.contains(panel)),
                    "Popup did not close at {name}"
                );
                anyhow::Ok(())
            })??;
        }
        self.search(
            "#code_quality.heap_mb",
            "Languages & Tools",
            "code_quality.heap_mb",
            cx,
        )?;
        self.click_row("code_quality.heap_mb", 65., cx)?;
        self.keys("cmd-a", cx)?;
        cx.simulate_input(self.window.into(), "383");
        self.settle(cx)?;
        self.window.update(cx, |view, window, cx| {
            ensure!(
                view.test_settings_state(window, cx).invalid,
                "Heap limit accepted an invalid value"
            );
            anyhow::Ok(())
        })??;
        self.capture("26-quality-limit", user, Guides::OtherDraft, cx)?;
        self.click(Footer::Reset, cx)?;
        self.search(
            "#code_quality.minimum_severity",
            "Languages & Tools",
            "code_quality.minimum_severity",
            cx,
        )?;
        self.click_row("code_quality.minimum_severity", 27., cx)?;
        self.check_popup("menu", cx)?;
        self.capture("27-quality-severity", user, Guides::Saved(false), cx)?;
        self.keys("end enter", cx)?;
        self.window.update(cx, |view, _, cx| {
            ensure!(
                view.test_minimum_severity(cx) == Some("BLOCKER"),
                "Unexpected severity"
            );
            anyhow::Ok(())
        })??;
        self.click(Footer::Reset, cx)?;
        self.search("#buffer_font_size", "Appearance", "buffer_font_size", cx)?;
        self.click_row("buffer_font_size", 65., cx)?;
        self.keys("cmd-a", cx)?;
        cx.simulate_input(self.window.into(), "75");
        self.settle(cx)?;
        self.window.update(cx, |view, window, cx| {
            ensure!(
                view.test_settings_state(window, cx).invalid,
                "Invalid number was not retained"
            );
            anyhow::Ok(())
        })??;
        self.capture("23-invalid-font", user, Guides::OtherDraft, cx)?;
        self.click(Footer::Reset, cx)?;
        self.keys("cmd-f escape", cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.search_focused && state.query.is_empty() && !state.invalid && !state.dirty
            );
            anyhow::Ok(())
        })??;
        self.window.update(cx, |view, window, cx| {
            let language = language::json_lang();
            ensure!(
                view.test_open_language_setting(
                    language.name().as_ref(),
                    "languages.$(language).tab_size",
                    window,
                    cx
                ),
                "Missing language settings"
            );
            anyhow::Ok(())
        })??;
        self.settle(cx)?;
        self.capture("24-language-setting", user, Guides::Saved(false), cx)?;
        self.keys("cmd-f escape", cx)?;
        self.capture("25-language-page", user, Guides::Saved(false), cx)?;
        ensure!(
            self.writes() == before,
            "A cancelled control wrote preferences"
        );
        Ok(())
    }

    fn writes(&self) -> (usize, usize) {
        (
            self.fs.write_count_for_path(paths::settings_file()),
            self.fs.write_count_for_path(&self.project_file),
        )
    }

    fn run(&mut self, root: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        use Guides::{Draft, Failed, Saved};
        let user = ui::t("User");
        let personal = paths::settings_file();
        let (before, project_before) = self.writes();
        self.settle(cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.search_focused && state.query.is_empty(),
                "Expected search focus: {state:?}"
            );
            println!(
                "Settings native accessibility enabled={}",
                window.is_a11y_active()
            );
            anyhow::Ok(())
        })??;
        self.capture("00-open", user, Saved(false), cx)?;
        for key in ["cmd-shift-e", "right", "down"] {
            self.keys(key, cx)?;
        }
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.section_focused,
                "Expected nested navigation: {state:?}"
            );
            anyhow::Ok(())
        })??;
        self.capture("01-section", user, Saved(false), cx)?;
        // The Editor page also exposes a language-specific Show Wrap Guides.
        let query = format!("{} {}", ui::t("Appearance"), ui::t("Guides"));
        self.search(&query, "Appearance", GUIDES, cx)?;
        self.capture("02-search", user, Saved(false), cx)?;
        self.toggle(cx)?;
        self.capture("03-draft", user, Draft(true), cx)?;
        self.search("#vim_mode", "Keymap", "vim_mode", cx)?;
        self.capture("04-another-page", user, Draft(true), cx)?;
        self.click(Footer::Reset, cx)?;
        self.search("#show_wrap_guides", "Appearance", GUIDES, cx)?;
        self.capture("05-reset", user, Saved(false), cx)?;
        ensure!(
            self.writes() == (before, project_before),
            "A draft or reset wrote settings"
        );

        self.toggle(cx)?;
        self.keys("cmd-s", cx)?;
        self.capture("06-applied", user, Saved(true), cx)?;
        ensure!(self.writes() == (before + 1, project_before));
        let applied = String::from_utf8(self.fs.read_file_sync(personal)?)?;
        let data: Value = parse_json_with_comments(&applied)?;
        ensure!(
            data[GUIDES] == true
                && data["external_note"] == "retained"
                && applied.contains("// Personal")
        );

        self.toggle(cx)?;
        cx.foreground_executor
            .block_test(self.fs.insert_file(personal, INVALID.as_bytes().to_vec()));
        let damaged = self.writes();
        self.click(Footer::Apply, cx)?;
        self.capture("07-invalid-file", user, Failed, cx)?;
        ensure!(
            self.writes() == damaged && self.fs.read_file_sync(personal)? == INVALID.as_bytes()
        );
        let repaired = applied.replace("retained", "repaired");
        cx.foreground_executor
            .block_test(self.fs.insert_file(personal, repaired.into_bytes()));
        let (repaired, _) = self.writes();
        self.click(Footer::Apply, cx)?;
        self.capture("08-retried", user, Saved(false), cx)?;
        ensure!(self.writes() == (repaired + 1, project_before));
        let personal_text = String::from_utf8(self.fs.read_file_sync(personal)?)?;
        let data: Value = parse_json_with_comments(&personal_text)?;
        ensure!(
            data[GUIDES] == false
                && data["external_note"] == "repaired"
                && personal_text.contains("// Personal")
        );

        self.project_scope(root, cx)?;
        self.capture("09-project", root, Saved(false), cx)?;
        self.toggle(cx)?;
        self.capture("10-project-draft", root, Draft(true), cx)?;
        self.click(Footer::Apply, cx)?;
        self.capture("11-project-applied", root, Saved(true), cx)?;
        ensure!(self.writes() == (repaired + 1, project_before + 1));
        let project_text = String::from_utf8(self.fs.read_file_sync(&self.project_file)?)?;
        let data: Value = parse_json_with_comments(&project_text)?;
        ensure!(
            data[GUIDES] == true && data["tab_size"] == 2 && project_text.contains("// Project")
        );

        let writes = self.writes();
        let viewport = self
            .window
            .update(cx, |_, window, _| window.viewport_size())?;
        cx.simulate_keystrokes(self.window.into(), "cmd-enter");
        self.assert_closed(cx)?;
        let owner = self.workspace;
        self.window = open_visual_window(
            cx,
            options(viewport.width.into(), viewport.height.into()),
            move |window, cx| {
                cx.new(|cx| SettingsWindow::test_with_workspace(Some(owner), window, cx))
            },
        )?;
        self.settle(cx)?;
        self.search("#show_wrap_guides", "Appearance", GUIDES, cx)?;
        self.window.update(cx, |view, window, cx| {
            let state = view.test_settings_state(window, cx);
            ensure!(
                state.scope.as_deref() == Some(user) && state.guides == Some(false) && !state.dirty
            );
            anyhow::Ok(())
        })??;
        self.edit_controls(cx)?;
        self.search("#show_wrap_guides", "Appearance", GUIDES, cx)?;
        self.project_scope(root, cx)?;
        self.capture("12-reopened", root, Saved(true), cx)?;
        self.toggle(cx)?;
        self.capture("13-before-cancel", root, Draft(false), cx)?;
        self.click(Footer::Cancel, cx)?;
        ensure!(
            self.writes() == writes
                && self.fs.read_file_sync(personal)? == personal_text.as_bytes()
                && self.fs.read_file_sync(&self.project_file)? == project_text.as_bytes(),
            "Reopening or cancelling wrote to a settings file"
        );
        Ok(())
    }
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(
        requested(output) && app.fs.is_fake(),
        "Expected an isolated settings preview"
    );
    let theme = if output.ends_with("settings-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if output.parent().is_some_and(|path| path.ends_with("en")) {
        "en"
    } else {
        "zh-CN"
    };
    ensure!(
        ui::is_chinese() == (locale == "zh-CN"),
        "Unexpected settings locale"
    );
    let fs = app.fs.as_fake();
    cx.foreground_executor
        .block_test(app.fs.create_dir(paths::config_dir()))?;
    let settings = json!({
        "theme": theme, "ui_language":locale, "show_wrap_guides":false,
        "external_note":"retained", "autosave":"off",
        "formatter":[{"external":{"command":"example-formatter","arguments":["--file","example.rs"]}},{"code_action":"source.organizeImports"}], "load_direnv":"disabled",
        "git":{"auto_fetch":{"enabled":false}}, "code_quality":{"automatic":false},
        "title_bar":{"show_sign_in":false}
    });
    let preferences = format!(
        "// Personal preferences\n{}\n",
        serde_json::to_string_pretty(&settings)?
    );
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        app.languages.add(language::json_lang());
        trusted_worktrees::init(Default::default(), cx);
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
        Ok(())
    })?;

    for (view, width, height, name) in [
        ("wide", 1120., 760., "storefront"),
        ("narrow", 626., 680., "inventory"),
    ] {
        let directory = output.join(view);
        std::fs::create_dir_all(&directory)?;
        let root = Path::new("/").join(name);
        cx.foreground_executor
            .block_test(fs.insert_file(paths::settings_file(), preferences.as_bytes().to_vec()));
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&preferences, cx).result()
        })?;
        cx.foreground_executor.block_test(fs.insert_tree(
            &root,
            json!({
                "main.rs":"fn main() {}\n", ".zed":{"settings.json":LOCAL}
            }),
        ));
        let project = cx.update(|cx| {
            Project::local(
                app.client.clone(),
                app.managed_resources.clone(),
                app.user_store.clone(),
                app.languages.clone(),
                app.fs.clone(),
                Some(Default::default()),
                project::LocalProjectFlags {
                    init_worktree_trust: true,
                    watch_global_configs: false,
                },
                cx,
            )
        });
        let project = add_visual_worktree(project, &root, cx)?;
        let worktree_id = cx.update(|cx| -> Result<_> {
            let project = project.read(cx);
            let id = project
                .find_project_path(root.join("main.rs"), cx)
                .context("Fixture source")?
                .worktree_id;
            let store = project.worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .context("Test trust store")?
                .update(cx, |trust, cx| {
                    trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
                });
            Ok(id)
        })?;
        cx.run_until_parked();
        let workspace = open_visual_window(cx, options(width, height), {
            let app = app.clone();
            let project = project.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            }
        })?;
        let window = open_visual_window(cx, options(width, height), move |window, cx| {
            cx.new(|cx| SettingsWindow::test_with_workspace(Some(workspace), window, cx))
        })?;
        let mut replay = Replay {
            workspace,
            window,
            directory,
            fs: fs.clone(),
            project_file: root.join(paths::local_settings_file_relative_path().as_std_path()),
        };
        let result = replay.run(name, cx);
        if cx.read(|cx| cx.windows().contains(&replay.window.into())) {
            replay
                .window
                .update(cx, |_, window, _| window.remove_window())?;
        }
        workspace.update(cx, |_, window, _| window.remove_window())?;
        // Both sizes share the app's SettingsStore. Removing the worktree emits
        // the event that releases its scope before the next fixture opens.
        project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
        cx.run_until_parked();
        result.with_context(|| format!("Settings {locale}/{theme}/{view}"))?;
        ensure!(
            cx.read(|cx| !cx
                .global::<SettingsStore>()
                .has_local_settings(worktree_id, cx)),
            "Settings retained a closed fixture scope"
        );
        println!("Verified {locale}/{theme}/{view} settings, recovery and cancellation");
    }
    Ok(())
}
