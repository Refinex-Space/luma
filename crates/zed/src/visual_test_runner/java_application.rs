#[path = "java_application/editing.rs"]
mod editing;
#[path = "java_application/hierarchy.rs"]
mod hierarchy;
#[path = "java_application/journey.rs"]
mod journey;
#[path = "java_application/junit.rs"]
mod junit;
#[path = "java_application/large_import.rs"]
mod large_import;
#[path = "java_application/services.rs"]
mod services;

use super::*;
use anyhow::ensure;
use debugger_ui::{debugger_panel::DebugPanel, java::ApplicationPreview};
use gpui::AnyWindowHandle;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use project::{
    WorktreeId,
    java_project::JavaSemanticState,
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use serde_json::{Value, json};
use std::{env, fs, time::Instant};
use terminal_view::{
    TerminalView,
    terminal_panel::{RunPanel, RunSnapshot, TerminalPanel, add_run_panel},
};
use theme::ActiveTheme as _;

const SOURCE: &str = "src/main/java/sample/launch/LaunchProbe.java";
const NAME: &str = "Local application";

pub(super) fn isolated(output: &Path) -> Result<()> {
    let folder = env::current_dir()?;
    let reactor = folder
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("luma-t25-spring-"));
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|name| reactor || name.starts_with("luma-isolated-t14-"))
            && env::temp_dir() == folder.join("tmp")
            && paths::home_dir() == &folder.join("home")
            && output.parent().and_then(Path::parent) == Some(folder.join("captures").as_path())
            && !output.exists()
            && output
                .parent()
                .is_some_and(|path| path.canonicalize().is_ok_and(|real| real == path)),
        "Expected a private visual fixture and a fresh output directory"
    );
    let root = if reactor {
        folder.join("reactor")
    } else {
        folder.join("workspace")
    };
    if reactor {
        large_import::validate(&root)?;
    } else {
        for module in ["application", "library"] {
            let file = root.join(module).join(SOURCE);
            ensure!(
                file.canonicalize()? == file
                    && fs::read(file)?
                        == include_bytes!(
                            "../../../project/src/debugger/java/fixtures/launch/LaunchProbe.java"
                        ),
                "Invalid dual-module Java fixture"
            );
        }
    }
    ensure!(!root.join(paths::local_settings_folder_name()).exists());
    ui::i18n::init(
        if output.parent().is_some_and(|parent| parent.ends_with("en")) {
            ui::i18n::Locale::English
        } else {
            ui::i18n::Locale::SimplifiedChinese
        },
    );
    run_visual_tests(root, false)
}

struct Scene<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    terminals: Entity<TerminalPanel>,
    tree: WorktreeId,
    output: &'a Path,
}

impl Scene<'_> {
    fn selected_run(&self, cx: &App) -> Result<RunSnapshot> {
        let owner = self.workspace.read(cx);
        let run = owner.panel::<RunPanel>(cx).context("Run tool window")?;
        ensure!(
            owner.is_panel_visible(run.entity_id(), cx)
                && !owner.is_panel_visible(self.terminals.entity_id(), cx),
            "The Java application should reveal Run and keep Terminal separate"
        );
        run.read(cx)
            .selected_run_for_test(cx)
            .context("Selected Java run")
    }

    fn view(&self, cx: &mut VisualTestAppContext) -> Result<Option<ApplicationPreview>> {
        self.handle.update(cx, |_, window, cx| {
            ApplicationPreview::read(self.workspace.read(cx), window, cx)
        })
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let handle: AnyWindowHandle = self.handle.into();
        cx.update_window(handle, |_, window, _| {
            ensure!(
                !window.is_window_active(),
                "Unexpected foreground activation at {name}"
            );
            window.refresh();
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
        for _ in 0..2 {
            cx.update_window(handle, |_, window, cx| window.simulate_next_frame(cx))?;
            cx.run_until_parked();
        }
        let mut stage = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(handle)?
            .write_to(&mut stage, image::ImageFormat::Png)?;
        stage.persist_noclobber(self.output.join(format!("{name}.png")))?;
        println!("Captured {name} active=false");
        Ok(())
    }

    fn open(&self, module: &str, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        self.open_path(root.join(module).join(SOURCE), cx)
    }

    fn open_path(&self, source: PathBuf, cx: &mut VisualTestAppContext) -> Result<()> {
        let open = self.handle.update(cx, |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                let file = workspace
                    .project()
                    .read(cx)
                    .find_project_path(&source, cx)
                    .context("Missing Java file")?;
                anyhow::Ok(workspace.open_path(file, None, true, window, cx))
            })
        })??;
        cx.background_executor.allow_parking();
        let opened = cx.foreground_executor.block_test(open);
        cx.background_executor.forbid_parking();
        let editor = opened?
            .downcast::<editor::Editor>()
            .context("Java editor")?;
        self.handle.update(cx, |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx)
        })?;
        cx.run_until_parked();
        Ok(())
    }

    fn settings(&self, cx: &mut VisualTestAppContext) -> Result<ApplicationPreview> {
        cx.dispatch_action(self.handle.into(), debugger_ui::java::EditApplication);
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            cx.run_until_parked();
            if let Some(view) = self.view(cx)? {
                ensure!(
                    !view.invalid,
                    "Java application editor failed during discovery"
                );
                if view.ready {
                    return Ok(view);
                }
            }
            ensure!(
                Instant::now() < deadline,
                "Java application editor timed out"
            );
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn keys(&self, input: &str, cx: &mut VisualTestAppContext) {
        cx.simulate_keystrokes(self.handle.into(), input);
        cx.run_until_parked();
    }

    fn arguments(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        for _ in 0..20 {
            self.keys("tab", cx);
            if self.view(cx)?.is_some_and(|view| view.arguments_focused) {
                return Ok(());
            }
        }
        anyhow::bail!("Keyboard could not reach program arguments")
    }

    fn run(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        self.capture("01-editor", cx)?;
        let initial = self.settings(cx)?;
        ensure!(
            initial.name_focused && initial.count == 3 && initial.jdk == Some(17),
            "Unexpected initial focus or module selection, focus={} count={} JDK={:?}",
            initial.name_focused,
            initial.count,
            initial.jdk
        );
        self.capture("02-application", cx)?;
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), NAME);
        self.arguments(cx)?;
        cx.simulate_input(self.handle.into(), "\"incomplete");
        self.keys("enter", cx);
        ensure!(
            self.view(cx)?.is_some_and(|view| view.invalid),
            "Invalid arguments were accepted"
        );
        self.capture("03-validation", cx)?;
        ensure!(
            self.view(cx)?
                .is_some_and(|view| view.arguments_focused && view.field_visible),
            "Invalid arguments field is outside the viewport"
        );
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), r#"--wait "one two" "" *"#);
        self.capture("04-arguments", cx)?;
        ensure!(
            self.view(cx)?
                .is_some_and(|view| view.arguments_focused && view.field_visible),
            "Edited arguments are outside the viewport"
        );
        self.keys("enter", cx);
        spring::wait_for(cx, 10, "saved Java selection", |cx| {
            Ok(
                ApplicationPreview::is_selected(self.workspace.read(cx), self.tree, NAME, cx)
                    .then_some(()),
            )
        })?;
        ensure!(
            self.view(cx)?.is_none(),
            "Expected the dialog to close after saving"
        );
        self.open("library", root, cx)?;
        let restored = self.settings(cx)?;
        ensure!(
            restored.jdk == Some(17),
            "Editor change retargeted the saved module"
        );
        self.capture("05-reopened", cx)?;
        self.keys("escape", cx);
        ensure!(self.view(cx)?.is_none());
        self.keys("ctrl-r", cx);
        let terminal = spring::wait_for(cx, 45, "managed Java run", |cx| {
            let owner = self.workspace.read(cx);
            let Some(task) = owner.running_task(cx) else {
                return Ok(None);
            };
            ensure!(
                task.label == NAME && task.can_stop,
                "Run did not own the selected configuration"
            );
            for pane in self.terminals.read(cx).panes() {
                for view in pane.read(cx).items_of_type::<TerminalView>() {
                    let terminal = view.read(cx).terminal();
                    let content = terminal.read(cx).get_content().replace(['\r', '\n'], "");
                    if content.contains("arguments=4") {
                        ensure!(
                            content.contains("/application/target/classes/")
                                && content.contains("jdk=17")
                                && content.contains("[--wait, one two, , *]"),
                            "Wrong module, JDK or argv"
                        );
                        return Ok(Some(terminal.clone()));
                    }
                }
            }
            Ok(None)
        })?;
        let first = cx.read(|cx| self.selected_run(cx))?;
        ensure!(
            first.label == NAME
                && first.run_id.is_some()
                && first.module.as_deref() == Some("multi-module-application-complete")
                && first.worktree.as_deref() == Some("workspace")
                && first.group_id == first.run_id
                && first.pid.is_some()
                && first.pid == cx.read(|cx| terminal.read(cx).task_pid())
                && first.can_stop
                && first.can_restart
                && first.exit_code.is_none(),
            "The selected process is not the managed Java application: {first:?}"
        );
        self.capture("06-run", cx)?;
        self.keys("cmd-4 enter", cx);
        self.handle.update(cx, |_, window, cx| {
            let owner = self.workspace.read(cx);
            let run = owner.panel::<RunPanel>(cx).context("Run panel")?;
            ensure!(
                owner.is_panel_visible(run.entity_id(), cx)
                    && run.focus_handle(cx).contains_focused(window, cx)
                    && self
                        .terminals
                        .read(cx)
                        .panes()
                        .into_iter()
                        .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                        .any(|view| {
                            view.read(cx).terminal() == &terminal
                                && view.focus_handle(cx).contains_focused(window, cx)
                        }),
                "Enter did not focus the selected live process inside Run"
            );
            anyhow::Ok(())
        })??;
        cx.simulate_input(self.handle.into(), "Q");
        self.keys("enter", cx);
        spring::wait_for(cx, 10, "Java completion", |cx| {
            Ok((self.workspace.read(cx).running_task(cx).is_none()
                && terminal.read(cx).get_content().contains("input=81"))
            .then_some(()))
        })?;
        let completed = cx.read(|cx| self.selected_run(cx))?;
        ensure!(
            completed.run_id == first.run_id
                && completed.exit_code == Some(0)
                && completed.pid == first.pid
                && completed.can_restart
                && !completed.can_stop
                && !completed.stopped
                && !completed.stopping
                && cx.read(|cx| terminal
                    .read(cx)
                    .task_exit_status()
                    .is_some_and(|status| status.success())),
            "Incorrect completion state: {completed:?}"
        );
        self.capture("07-completed", cx)?;
        self.open("library", root, cx)?;
        self.keys("cmd-4 cmd-r", cx);
        let second = spring::wait_for(cx, 45, "rerun the selected Java application", |cx| {
            let Some(task) = self
                .workspace
                .read(cx)
                .running_task(cx)
                .filter(|task| task.can_stop)
            else {
                return Ok(None);
            };
            let run = self.selected_run(cx)?;
            let output = self
                .terminals
                .read(cx)
                .panes()
                .into_iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                .find_map(|view| {
                    let terminal = view.read(cx).terminal().read(cx);
                    (terminal.task_pid() == run.pid
                        && run.can_stop
                        && terminal.task_exit_status().is_none())
                    .then(|| terminal.get_content().replace(['\r', '\n'], ""))
                });
            let Some(output) = output.filter(|output| output.contains("arguments=4")) else {
                return Ok(None);
            };
            ensure!(
                run.pid.is_some()
                    && run.pid != first.pid
                    && run.run_id == Some(task.run_id)
                    && run.run_id != first.run_id
                    && run.group_id == first.group_id
                    && run.module == first.module
                    && run.can_stop
                    && run.can_restart
                    && output.contains("/application/target/classes/")
                    && output.contains("jdk=17")
                    && output.contains("[--wait, one two, , *]"),
                "Rerun lost its module or group: {run:?}"
            );
            Ok(Some(run))
        })?;
        self.capture("07-rerun", cx)?;
        self.keys("cmd-f2", cx);
        spring::wait_for(cx, 10, "stop active Java run", |cx| {
            Ok(self
                .workspace
                .read(cx)
                .running_task(cx)
                .is_none()
                .then_some(()))
        })?;
        let stopped = cx.read(|cx| self.selected_run(cx))?;
        ensure!(
            stopped.run_id == second.run_id
                && stopped.stopped
                && !stopped.stopping
                && !stopped.can_stop
                && stopped.can_restart
                && stopped.pid == second.pid,
            "Only the restarted instance should be stopped: {stopped:?}"
        );
        self.capture("08-stopped", cx)?;
        self.open("library", root, cx)?;
        self.keys("ctrl-shift-r", cx);
        spring::wait_for(cx, 35, "current Java file on JDK 21", |cx| {
            let context_run = self
                .terminals
                .read(cx)
                .panes()
                .into_iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
                .any(|view| {
                    let output = view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .get_content()
                        .replace(['\r', '\n'], "");
                    output.contains("/library/target/classes/")
                        && output.contains("jdk=21")
                        && output.contains("arguments=0")
                });
            let owner = self.workspace.read(cx);
            ensure!(
                ApplicationPreview::is_selected(owner, self.tree, NAME, cx),
                "Context launch changed the selection"
            );
            Ok((context_run && owner.running_task(cx).is_none()).then_some(()))
        })?;
        self.capture("09-context", cx)?;
        self.open("application", root, cx)?;
        self.handle.update(cx, |_, window, cx| {
            let editor = self
                .workspace
                .read(cx)
                .active_item_as::<editor::Editor>(cx)
                .context("Java editor")?;
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_point_silently(
                    language::Point::new(25, 8),
                    window,
                    cx,
                )
            });
            anyhow::Ok(())
        })??;
        self.keys("cmd-f8", cx);
        let expected: Arc<Path> = root.join("application").join(SOURCE).into();
        let breakpoints = cx.read(|cx| {
            self.workspace
                .read(cx)
                .project()
                .read(cx)
                .breakpoint_store()
        });
        ensure!(
            cx.read(|cx| breakpoints.read(cx).breakpoints_from_path(&expected).len()) == 1,
            "Missing Java breakpoint"
        );
        self.capture("10-breakpoint", cx)?;
        self.open("library", root, cx)?;
        self.keys("ctrl-d", cx);
        let session = spring::wait_for(cx, 45, "debug selected Java application", |cx| {
            let owner = self.workspace.read(cx);
            let Some(active) = owner
                .panel::<DebugPanel>(cx)
                .and_then(|panel| panel.read(cx).active_session())
            else {
                return Ok(None);
            };
            let session = active.read(cx).session(cx);
            ensure!(
                !session.read(cx).is_terminated(),
                "Java session ended before the breakpoint"
            );
            let Some(frame) = breakpoints.read(cx).active_position() else {
                return Ok(None);
            };
            ensure!(
                frame.path == expected,
                "Debugger selected a same-named class from the wrong module"
            );
            let file = owner
                .active_project_path(cx)
                .and_then(|path| owner.project().read(cx).absolute_path(&path, cx));
            Ok((file.as_deref() == Some(expected.as_ref())
                && session.read(cx).thread_status(frame.thread_id)
                    == project::debugger::session::ThreadStatus::Stopped)
                .then_some(session))
        })?;
        self.capture("11-debug", cx)?;
        self.keys("cmd-f2", cx);
        spring::wait_for(cx, 15, "debug session termination", |cx| {
            Ok((session.read(cx).is_terminated()
                && breakpoints.read(cx).active_position().is_none())
            .then_some(()))
        })?;
        self.capture("12-debug-stopped", cx)?;
        Ok(())
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    fs::create_dir(output)?;
    let setup = root.parent().context("fixture")?.join("setup.json");
    let spec: Value = serde_json::from_slice(&fs::read(setup)?)?;
    ensure!(spec["case"] == "installed" && spec["arguments"][0] == "-p");
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    let mut config = json!({
        "theme":theme,"ui_language":locale,"load_direnv":"disabled","autosave":"off",
        "git":{"auto_fetch":{"enabled":false}},"code_quality":{"automatic":false},
        "terminal":{"dock":"bottom","starts_open":false},"title_bar":{"show_sign_in":false},
        "jdk":{"projects":{(root.to_str().context("root")?):
            {"sdk":spec["projectJdk"],"jdtls":spec["jdk"],"modules":{"library":{"sdk":spec["other"]}}}}},
        "maven":{"auto_import":false,"offline":true,"use_wrapper":false,
            "settings":spec["mavenSettings"],"global_settings":spec["globalSettings"],"local_repository":spec["repository"],
            "importer_java_home":spec["projectJdk"],"runner_java_home":spec["projectJdk"]},
        "lsp":{"jdtls":{"binary":{"path":"/usr/bin/sandbox-exec","arguments":spec["arguments"],"env":spec["env"]},
            "settings":spec["options"]["settings"]}}
    });
    let services = spec["services"].as_str();
    let large_import = root.ends_with("reactor");
    let support = spec["support"].as_str();
    if support.is_some() {
        ensure!(large_import);
        config["auto_install_extensions"] = json!({"html":false,"java":false});
    }
    if large_import {
        config["jdk"]["projects"][root.to_str().context("project")?]["modules"] = json!({});
        cx.update(|cx| {
            settings_ui::set_project_structure_preview_size(size(px(990.), px(710.)), cx)
        });
    }
    let hierarchy = spec["hierarchy"] == true;
    let editing = spec["editing"] == true;
    if let Some(mode) = services {
        ensure!(matches!(mode, "ready" | "missing"));
        config["jdk"]["projects"][root.to_str().context("root")?]["spring"] = spec["other"].clone();
        if mode == "ready" {
            let jar = root
                .parent()
                .context("isolated application")?
                .join("tools/spring-boot-language-server-2.5.0-SNAPSHOT-exec.jar");
            ensure!(jar.canonicalize()? == jar);
            config["lsp"]["spring-boot"] = json!({"settings":{"server_jar":jar}});
            let settings = paths::settings_file();
            ensure!(settings.starts_with(paths::home_dir()));
            fs::create_dir_all(settings.parent().context("fixture settings")?)?;
            serde_json::to_writer(fs::File::create_new(settings)?, &config)?;
            cx.update(|cx| {
                settings_ui::set_project_structure_preview_size(size(px(910.), px(665.)), cx)
            });
        }
    }
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&config.to_string(), cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        tasks_ui::init(cx);
        debugger_ui::init(cx);
        dap_adapters::init(cx);
        cx.clear_key_bindings();
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    if hierarchy || editing || large_import {
        cx.update(call_hierarchy::init);
        app.languages.add(completion::java()?);
    } else {
        app.languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
    }
    app.languages.add(Arc::new(Language::new(
        LanguageConfig {
            name: "regex".into(),
            ..Default::default()
        },
        None,
    )));
    let adapter = FakeLspAdapter {
        name: "jdtls",
        initialization_options: Some(spec["options"].clone()),
        ..Default::default()
    };
    let recovery = if let Some(mode) = support {
        Some(large_import::Support::new(mode, adapter, &app, cx)?)
    } else {
        app.languages.register_fake_lsp_adapter("Java", adapter);
        None
    };
    let project = spring::local_java_project(&app, cx);
    let project = add_visual_worktree(project, root, cx)?;
    let tree = cx.update(|cx| {
        let project = project.read(cx);
        let store = project.worktree_store();
        let tree = project
            .visible_worktrees(cx)
            .next()
            .context("worktree")?
            .read(cx)
            .id();
        TrustedWorktrees::try_get_global(cx)
            .context("trust store")?
            .update(cx, |trusted, cx| {
                trusted.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
        anyhow::Ok(tree)
    })?;
    let dimensions = if output.ends_with("compact") {
        size(px(690.), px(590.))
    } else if output.ends_with("short") {
        size(px(492.), px(486.))
    } else {
        size(px(1170.), px(820.))
    };
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: dimensions,
            })),
            show: false,
            focus: false,
            ..Default::default()
        },
        {
            let project = project.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            }
        },
    )?;
    let (workspace, mut context) = handle.update(cx, |multi, window, cx| {
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let load = DebugPanel::load(workspace.downgrade(), &mut context);
    let debugger = cx.foreground_executor.block_test(load)?;
    let terminals = cx
        .foreground_executor
        .block_test(TerminalPanel::load(workspace.downgrade(), context))?;
    cx.background_executor.forbid_parking();
    handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.add_panel(terminals.clone(), window, cx);
            workspace.add_panel(debugger, window, cx);
            add_run_panel(workspace, debugger_ui::ChooseRunConfiguration, window, cx);
            workspace.finish_dock_restoration(cx);
        })
    })?;
    let scene = Scene {
        handle,
        workspace,
        terminals,
        tree,
        output,
    };
    if large_import {
        scene.import_reactor(root, recovery, cx)?;
    } else {
        scene.open("application", root, cx)?;
    }
    let server = spring::wait_for(cx, 52, "local Java import", |cx| {
        let project = project.read(cx);
        let JavaSemanticState::Ready(version) = project.java_semantic_state(tree, None) else {
            return Ok(None);
        };
        Ok(project
            .lsp_store()
            .read(cx)
            .language_server_for_id(version.server))
    })?;
    let result = if large_import {
        scene.navigate_reactor(root, cx)
    } else if editing {
        scene.editing(root, cx)
    } else if hierarchy {
        scene.hierarchy(root, cx)
    } else if spec["junit"] == true {
        scene.junit(root, cx)
    } else if spec["breakpoints"] == true {
        scene.breakpoint_journey(root, cx)
    } else if spec["journey"] == true {
        scene.debug_journey(root, cx)
    } else if let Some(mode) = services {
        scene.services(root, mode == "ready", cx)
    } else {
        scene.run(root, cx)
    };
    if result.is_err() {
        scene.capture("unexpected", cx)?;
        cx.update(|cx| {
            scene.workspace.update(cx, |workspace, cx| {
                if let Some(task) = workspace.running_task(cx) {
                    workspace.stop_running_task(task.run_id, cx);
                }
                workspace
                    .project()
                    .read(cx)
                    .dap_store()
                    .update(cx, |store, cx| store.shutdown_sessions(cx).detach());
            })
        });
    }
    if services.is_some() {
        scene.stop_services(cx)?;
    }
    if let Some(task) = server.shutdown() {
        cx.background_executor.allow_parking();
        cx.foreground_executor
            .block_test(task)
            .context("Stopping Java LS")?;
        cx.background_executor.forbid_parking();
    }
    // Revoking trust may have already started the asynchronous shutdown.
    spring::wait_for(cx, 12, "JDT LS process exit", |_| {
        Ok((server.process_id().is_none() && !server.is_connected()).then_some(()))
    })?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    result
}
