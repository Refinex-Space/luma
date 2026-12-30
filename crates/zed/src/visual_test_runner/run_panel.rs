use super::*;
use anyhow::ensure;
use debugger_ui::debugger_panel::DebugPanel;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use std::{os::unix::process::ExitStatusExt as _, process::ExitStatus};
use terminal_view::{
    TerminalView,
    terminal_panel::{RunPanel, TerminalPanel, add_run_panel, completed_display_task},
};
use theme::ActiveTheme as _;
use workspace::dock::Panel;

const ROOT: &str = "/warehouse";
const FILE: &str = "/warehouse/src/inventory.rs";
const CHECK: &str = "Inventory checks";
const TEST: &str = "Reservation tests";
const SUCCESS: &str = "12 checks passed";
const FAILURE: &str = "1 test failed";
const CHECK_OUTPUT: &[u8] = b"Inventory checks\n\n  Available stock      OK\n  Reserved stock       OK\n  Warehouse totals     OK\n\n12 checks passed\n";
const TEST_OUTPUT: &[u8] = b"Reservation tests\n\n  reserve_available_stock      ok\n  reject_out_of_stock          FAILED\n\n1 test failed\n";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("run-dark") || output.ends_with("run-light")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Empty,
    Choose,
    List,
    Toolbar,
    Center,
    Dock,
    Closed,
}

struct Replay {
    handle: WindowHandle<MultiWorkspace>,
    directory: PathBuf,
    run: Entity<RunPanel>,
    terminals: Entity<TerminalPanel>,
}

impl Replay {
    fn prepare(
        handle: WindowHandle<MultiWorkspace>,
        directory: PathBuf,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        std::fs::create_dir_all(&directory)?;
        let owner = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
        let mut context = handle.update(cx, |_, window, cx| window.to_async(cx))?;
        let load = DebugPanel::load(owner.downgrade(), &mut context);
        cx.background_executor.allow_parking();
        let debugger = cx.foreground_executor.block_test(load);
        cx.background_executor.forbid_parking();
        let debugger = debugger?;
        let (run, terminals, open) = handle.update(cx, |_, window, cx| {
            owner.update(cx, |workspace, cx| {
                ensure!(
                    !window.is_window_active(),
                    "Workspace activated during setup"
                );
                // A live terminal provider would permit the chooser to spawn a shell.
                let terminals = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                workspace.add_panel(terminals.clone(), window, cx);
                workspace.add_panel(debugger, window, cx);
                add_run_panel(workspace, debugger_ui::ChooseRunConfiguration, window, cx);
                workspace.finish_dock_restoration(cx);
                let run = workspace.panel::<RunPanel>(cx).context("Run tool window")?;
                let file = workspace
                    .project()
                    .read(cx)
                    .find_project_path(FILE, cx)
                    .context("Fixture file")?;
                let open = workspace.open_path(file, None, true, window, cx);
                anyhow::Ok((run, terminals, open))
            })
        })??;
        cx.foreground_executor.block_test(open)?;
        let replay = Self {
            handle,
            directory,
            run,
            terminals,
        };
        replay.settle(cx)?;
        Ok(replay)
    }

    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(250));
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                ensure!(!window.is_window_active(), "Run replay acquired OS focus");
                window.simulate_next_frame(cx);
                window.refresh();
                anyhow::Ok(())
            })??;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn keys(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn add_output(&self, center: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                let (pane, title, output, exit) = if center {
                    (
                        workspace.active_pane().clone(),
                        CHECK,
                        CHECK_OUTPUT,
                        ExitStatus::default(),
                    )
                } else {
                    let pane = self
                        .terminals
                        .read(cx)
                        .panes()
                        .into_iter()
                        .next()
                        .context("Terminal dock pane")?
                        .clone();
                    (pane, TEST, TEST_OUTPUT, ExitStatus::from_raw(1 << 8))
                };
                let view = completed_display_task(workspace, title, output, exit, window, cx)?;
                pane.update(cx, |pane, cx| {
                    pane.add_item_inner(Box::new(view), false, false, !center, None, window, cx);
                });
                anyhow::Ok(())
            })
        })??;
        self.settle(cx)
    }

    fn check_tree(window: &gpui::Window, screen: Screen) -> Result<()> {
        if !window.is_a11y_active() {
            println!("No native accessibility client attached to {screen:?}");
            return Ok(());
        }
        let snapshot = window
            .debug_a11y_tree_json()
            .context("Native accessibility tree")?;
        let tree: serde_json::Value = serde_json::from_str(&snapshot)?;
        let nodes = tree["nodes"].as_object().context("Accessibility nodes")?;
        let has = |role: &str, label: &str| {
            nodes
                .values()
                .any(|node| node["aria"]["role"] == role && node["aria"]["label"] == label)
        };
        ensure!(has("Toolbar", ui::t("Run")), "Missing Run toolbar");
        ensure!(
            has("Button", ui::t("Choose Run Configuration")),
            "Missing configuration chooser"
        );
        if screen == Screen::Empty {
            ensure!(has("Status", ui::t("No task results in this workspace.")));
        } else {
            ensure!(has("ListBoxOption", CHECK) && has("ListBoxOption", TEST));
            ensure!(has("Button", ui::t("Open original output")));
        }
        Ok(())
    }

    fn capture(&self, name: &str, screen: Screen, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            ensure!(!window.is_window_active(), "Unexpected OS focus at {name}");
            let workspace = multi.workspace().read(cx);
            let run_visible = workspace.is_panel_visible(self.run.entity_id(), cx);
            let terminal_visible = workspace.is_panel_visible(self.terminals.entity_id(), cx);
            let run_focus = self.run.focus_handle(cx);
            let selecting = window
                .context_stack()
                .iter()
                .any(|context| context.contains("RunModal"));
            ensure!(
                selecting == (screen == Screen::Choose),
                "Wrong chooser state at {name}"
            );
            ensure!(
                workspace.running_task(cx).is_none(),
                "A real task was launched"
            );
            ensure!(self.run.read(cx).icon_tooltip(window, cx) == Some(ui::t("Run")));
            let center: Vec<_> = workspace
                .panes()
                .iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                .collect();
            let terminal_panel = self.terminals.read(cx);
            let dock: Vec<_> = terminal_panel
                .panes()
                .into_iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                .collect();
            let loaded = !matches!(screen, Screen::Empty | Screen::Choose);
            ensure!(
                center.len() == usize::from(loaded) && dock.len() == usize::from(loaded),
                "Unexpected console count at {name}"
            );
            for (views, title, output) in [(&center, CHECK, SUCCESS), (&dock, TEST, FAILURE)] {
                for view in views {
                    let view = view.read(cx);
                    let terminal = view.terminal().read(cx);
                    ensure!(view.is_read_only() && !terminal.is_pty() && terminal.pid().is_none());
                    ensure!(
                        terminal
                            .task()
                            .is_some_and(|task| task.spawned_task.label == title)
                    );
                    ensure!(
                        terminal.get_content().contains(output),
                        "Wrong task result at {name}"
                    );
                }
            }
            match screen {
                Screen::Empty | Screen::List | Screen::Toolbar => {
                    ensure!(
                        run_visible && !terminal_visible && run_focus.contains_focused(window, cx)
                    );
                    ensure!(run_focus.is_focused(window) == (screen != Screen::Toolbar));
                    if screen == Screen::List {
                        let fill =
                            gpui::Background::from(cx.theme().colors().ghost_element_selected);
                        let viewport = window.viewport_size();
                        let scale = window.scale_factor();
                        let detail = self
                            .run
                            .read(cx)
                            .selected_run_for_test(cx)
                            .context("Missing selected run")?;
                        let success = name == "03-consoles";
                        ensure!(
                            detail.label == if success { CHECK } else { TEST }
                                && detail.exit_code == Some(i32::from(!success))
                                && detail.pid.is_none()
                                && !detail.can_stop
                                && !detail.can_restart,
                            "Incorrect result details at {name}: {detail:?}"
                        );
                        let list_width = if viewport.width < window.rem_size() * 36. {
                            viewport.width
                        } else {
                            (viewport.width * 0.29)
                                .clamp(window.rem_size() * 14., window.rem_size() * 23.)
                        };
                        let selected = window
                            .painted_quads()
                            .into_iter()
                            .filter(|quad| quad.background == fill)
                            .map(|quad| quad.bounds.map(|value| px(value.0 / scale)))
                            .find(|bounds| {
                                bounds.size.width > list_width * 0.8
                                    && bounds.size.width <= list_width
                                    && bounds.size.height > px(16.)
                            })
                            .context("Selected run row did not render")?;
                        ensure!(
                            selected.left() >= px(0.)
                                && selected.right() <= viewport.width
                                && selected.top() >= px(0.)
                                && selected.bottom() <= viewport.height,
                            "Clipped run row at {name}"
                        );
                    }
                    Self::check_tree(window, screen)?;
                }
                Screen::Choose => ensure!(run_visible && !terminal_visible),
                Screen::Center | Screen::Closed => {
                    let active = workspace
                        .active_item_as::<TerminalView>(cx)
                        .context("Editor console")?;
                    ensure!(
                        center.first() == Some(&active)
                            && active.focus_handle(cx).contains_focused(window, cx)
                    );
                    ensure!(!terminal_visible && run_visible == (screen == Screen::Center));
                }
                Screen::Dock => {
                    let output = dock.first().context("Dock console")?;
                    ensure!(
                        !run_visible
                            && terminal_visible
                            && output.focus_handle(cx).contains_focused(window, cx)
                    );
                }
            }
            println!(
                "Captured {name} {screen:?} {:?} active=false",
                window.viewport_size()
            );
            Ok(())
        })??;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.directory.join(format!("{name}.png")))?;
        Ok(())
    }

    fn run(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.keys("cmd-4", cx)?;
        self.capture("01-empty", Screen::Empty, cx)?;
        self.keys("enter", cx)?;
        self.capture("02-choose", Screen::Choose, cx)?;
        self.keys("escape", cx)?;
        self.add_output(false, cx)?;
        self.add_output(true, cx)?;
        self.keys("home", cx)?;
        self.capture("03-consoles", Screen::List, cx)?;
        self.keys("tab", cx)?;
        self.capture("04-toolbar", Screen::Toolbar, cx)?;
        self.keys("shift-tab", cx)?;
        self.keys("enter", cx)?;
        self.capture("05-center", Screen::Center, cx)?;
        self.keys("cmd-4", cx)?;
        self.keys("end", cx)?;
        self.capture("06-dock-selection", Screen::List, cx)?;
        self.keys("enter", cx)?;
        self.capture("07-dock", Screen::Dock, cx)?;
        self.keys("cmd-4", cx)?;
        self.capture("08-return", Screen::List, cx)?;
        self.keys("cmd-4", cx)?;
        self.capture("09-closed", Screen::Closed, cx)
    }
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(app.fs.is_fake(), "Run replay requires an in-memory project");
    let theme = if output.ends_with("run-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    ensure!(output.parent().is_some_and(|path| path.ends_with(locale)));
    let settings = json!({
        "theme": theme, "ui_language": locale, "load_direnv":"disabled", "autosave":"off",
        "git":{"auto_fetch":{"enabled":false}}, "code_quality":{"automatic":false},
        "terminal":{"dock":"bottom","starts_open":false}, "title_bar":{"show_sign_in":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        debugger_ui::init(cx);
        dap_adapters::init(cx);
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    app.languages.add(language::rust_lang());
    app.languages.add(Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "regex".into(),
            ..Default::default()
        },
        None,
    )));
    cx.foreground_executor
        .block_test(app.fs.as_fake().insert_tree(
            ROOT,
            json!({
                "src": { "inventory.rs": concat!(
                    "pub struct Inventory {\n",
                    "    pub stock: u32,\n",
                    "    pub reserved: u32,\n",
                    "}\n\n",
                    "impl Inventory {\n",
                    "    pub fn available(&self) -> u32 {\n",
                    "        self.stock.saturating_sub(self.reserved)\n",
                    "    }\n\n",
                    "    pub fn reserve(&mut self, amount: u32) -> bool {\n",
                    "        if amount > self.available() {\n",
                    "            return false;\n",
                    "        }\n",
                    "        self.reserved += amount;\n",
                    "        true\n",
                    "    }\n",
                    "}\n"
                )},
                ".zed": { "tasks.json": json!([
                    {"label": CHECK, "command": "inventory-checks"},
                    {"label": TEST, "command": "reservation-tests"}
                ]).to_string() }
            }),
        ));
    for (view, width, height) in [("wide", 1080., 744.), ("narrow", 480., 632.)] {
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
        let project = add_visual_worktree(project, Path::new(ROOT), cx)?;
        cx.update(|cx| -> Result<()> {
            let project = project.read(cx);
            ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 1);
            let tree = project
                .find_project_path(FILE, cx)
                .context("Fixture worktree")?
                .worktree_id;
            let store = project.worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .context("Fixture trust")?
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
            Ok(())
        })?;
        let app = app.clone();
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
                let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            },
        )?;
        let result =
            Replay::prepare(handle, output.join(view), cx).and_then(|replay| replay.run(cx));
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        result?;
    }
    Ok(())
}
