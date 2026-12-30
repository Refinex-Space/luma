//! Replay a verified Wrapper report without letting the visual driver run project code.

use super::{
    add_visual_worktree, open_visual_window, run_visual_tests,
    spring::{selected, wait_for},
};
use anyhow::{Context as _, Result, ensure};
use debugger_ui::gradle::{self as view, ShowGradleProjects};
use gpui::{
    AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use project::{
    LocalProjectFlags, Project,
    gradle::GradleProject,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use std::{env, fs, path::Path, sync::Arc};
use workspace::{AppState, MultiWorkspace, Workspace};

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    let sample = output
        .parent()
        .context("Missing isolated Gradle directory")?;
    ensure!(
        sample.parent() == Some(Path::new("/private/tmp"))
            && sample
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("luma-gradle-visual-"))
            && sample.canonicalize()? == sample
            && matches!(
                output.file_name().and_then(|name| name.to_str()),
                Some("wide" | "compact")
            ),
        "Expected a private Gradle visual fixture and a wide or compact output directory"
    );
    let root = sample.join("multiproject");
    let report = sample.join("report.json");
    ensure!(
        root.canonicalize()? == root
            && report.canonicalize()? == report
            && report.metadata()?.len() <= 16 * 1024 * 1024
            && !root.join("gradlew").exists(),
        "Expected a model replay without a runnable Wrapper"
    );
    fs::create_dir(output)?;
    let home = output.join("home");
    let tmp = output.join("tmp");
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir(&tmp)?;
    // SAFETY: main enters this function before GPUI starts its executors.
    unsafe {
        for (key, _) in env::vars_os() {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_GRADLE_VISUAL"
                )
            ) {
                env::remove_var(key);
            }
        }
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("TMPDIR", &tmp);
        env::set_var("PATH", home.join("bin"));
    }
    ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated UI settings and storage"
    );
    ui::i18n::init(
        if root.join("app/build.gradle").is_file() && output.ends_with("wide") {
            ui::i18n::Locale::English
        } else {
            ui::i18n::Locale::SimplifiedChinese
        },
    );
    run_visual_tests(root, false)
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let report = fs::read(
        root.parent()
            .context("Missing sample directory")?
            .join("report.json"),
    )?;
    let settings =
        json!({"code_quality":{"automatic":false}, "maven":{"auto_import":false,"offline":true}});
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let composite = root.join("app/build.gradle").is_file();
    let project = cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
        debugger_ui::init(cx);
        if composite {
            cx.clear_key_bindings();
            for asset in [
                settings::DEFAULT_KEYMAP_PATH,
                settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
            ] {
                let mut bindings =
                    settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)?;
                for binding in &mut bindings {
                    binding.set_meta(settings::KeybindSource::Default.meta());
                }
                cx.bind_keys(bindings);
            }
        }
        anyhow::Ok(Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        ))
    })?;
    let project = add_visual_worktree(project, root, cx)?;
    let anchor = if composite {
        "app/build.gradle"
    } else {
        "app/build.gradle.kts"
    };
    let (tree, store, trust) = wait_for(cx, 10, "the Gradle worktree", |cx| {
        let project = project.read(cx);
        let Some(path) = project.find_project_path(root.join(anchor), cx) else {
            return Ok(None);
        };
        Ok(project.entry_for_path(&path, cx).map(|_| {
            (
                path.worktree_id,
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx),
            )
        }))
    })?;
    trust
        .context("Missing worktree trust")?
        .update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
    let model = project.update(cx, |project, cx| {
        if composite {
            project.replay_gradle_composite_for_test(
                root.to_owned(),
                root.parent().context("Report directory")?,
                cx,
            )
        } else {
            project.set_gradle_project_for_test(tree, root.to_owned(), &report, cx)
        }
    })?;
    let compact = output.ends_with("compact");
    let width = if compact { 560. } else { 1280. };
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(800.)),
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
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let probe = Probe {
        handle,
        workspace,
        model,
        compact,
        output,
    };
    let result = if composite {
        probe.composite(cx)
    } else {
        probe.exercise(cx)
    };
    if let Err(error) = result {
        probe.capture("failed", cx)?;
        return Err(error);
    }
    Ok(())
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    model: Arc<GradleProject>,
    compact: bool,
    output: &'a Path,
}

impl Probe<'_> {
    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| {
            ensure!(
                !window.is_window_active(),
                "Unexpected activation at {name}"
            );
            window.refresh();
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
        let image = cx.capture_screenshot(self.handle.into())?;
        let width = if self.compact { 560 } else { 1280 };
        ensure!(
            image.height() > 0 && image.width() * 800 == image.height() * width,
            "Incorrect window aspect ratio"
        );
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn check(&self, count: usize, task: Option<&str>, cx: &mut VisualTestAppContext) -> Result<()> {
        wait_for(cx, 10, "the expected Gradle selection", |cx| {
            let workspace = self.workspace.read(cx);
            let Some(model) = view::ready(workspace, cx) else {
                return Ok(None);
            };
            ensure!(
                Arc::ptr_eq(&self.model, &model),
                "Unexpected Gradle model change"
            );
            ensure!(
                view::status(workspace, cx) == Some((false, false)),
                "Unexpected Gradle operation"
            );
            let selection = view::selection(workspace, cx);
            ensure!(
                selection == Some((self.compact, count, 0)),
                "Expected {count} results, got {selection:?}"
            );
            ensure!(
                view::selected_task(workspace, cx).as_deref() == task,
                "Incorrect task selection"
            );
            Ok(Some(()))
        })
    }

    fn search(&self, query: &str, count: usize, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.handle.into(), "/");
        cx.capture_screenshot(self.handle.into())?;
        cx.simulate_input(self.handle.into(), query);
        self.check(count, None, cx)
    }

    fn clear(&self, cx: &mut VisualTestAppContext) {
        cx.simulate_keystrokes(self.handle.into(), "escape escape");
        cx.run_until_parked();
    }

    fn composite(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let model = &self.model;
        ensure!(model.included_builds.len() == 3 && model.modules.len() == 9 && !model.incomplete);
        let keys = |input: &str, cx: &mut VisualTestAppContext| {
            cx.simulate_keystrokes(self.handle.into(), input);
            cx.run_until_parked();
        };
        cx.capture_screenshot(self.handle.into())?;
        cx.dispatch_action(self.handle.into(), ShowGradleProjects);
        wait_for(cx, 10, "the composite build", |cx| {
            Ok(view::ready(self.workspace.read(cx), cx))
        })?;
        cx.capture_screenshot(self.handle.into())?;
        keys("right right", cx);
        self.check(9, None, cx)?;
        self.capture("01-modules", cx)?;
        keys("tab", cx);
        cx.capture_screenshot(self.handle.into())?;
        let keystroke = gpui::Keystroke::parse("enter")?;
        cx.dispatch_keystroke(self.handle.into(), keystroke.clone());
        cx.simulate_event(self.handle.into(), gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
        // PopoverMenu takes focus only once its deferred element has been drawn.
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(self.handle.into())?;
        }
        self.capture("02-builds", cx)?;
        ensure!(
            self.handle
                .update(cx, |_, window, cx| view::build_menu_focused(
                    self.workspace.read(cx),
                    window,
                    cx
                ))?,
            "Tab did not reach the build selector"
        );
        keys("end enter", cx);
        self.check(2, None, cx)?;
        self.capture("03-south", cx)?;
        keys("right", cx);
        self.check(2, None, cx)?;
        self.capture("04-source-sets", cx)?;
        keys("right right right", cx);
        self.search(":south:core:stamp", 1, cx)?;
        keys("down", cx);
        self.check(1, Some(":south:core:stamp"), cx)?;
        self.capture("05-qualified-task", cx)?;
        self.clear(cx);
        keys("escape right", cx);
        self.check(model.test_tasks.len(), None, cx)?;
        self.capture("06-test-tasks", cx)?;
        keys("left left", cx);
        let query = "dev.north:core:1";
        let direct = model
            .modules
            .iter()
            .flat_map(|module| &module.dependencies)
            .filter(|edge| edge.requested == query)
            .count();
        ensure!(direct > 0);
        self.search(query, direct, cx)?;
        self.capture("07-replacement", cx)?;
        keys("enter", cx);
        wait_for(cx, 10, "north module", |cx| {
            Ok(view::ready(self.workspace.read(cx), cx))
        })?;
        self.capture("08-target-module", cx)?;
        keys("right", cx);
        self.check(1, None, cx)?;
        self.capture("09-subproject-script", cx)?;
        keys("enter", cx);
        let target = model.root.join("tools/alpha/core/build.gradle");
        wait_for(cx, 10, "the north build script", |cx| {
            Ok(selected(
                self.workspace.read(cx),
                &target,
                lsp::Position::new(0, 0),
                "",
                cx,
            )
            .map(|_| ()))
        })?;
        self.capture("10-build-editor", cx)?;
        ensure!(
            !model.root.join("tools/beta/core/stamp.txt").exists(),
            "Task selection changed the project"
        );
        Ok(())
    }

    fn exercise(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let model = &self.model;
        ensure!(
            model.wrapper
                && !model.incomplete
                && model.gradle_version == "8.14.3"
                && model.jvm_version == 21
                && model.modules.len() == 4,
            "Invalid Gradle replay"
        );
        let modules = &model.modules;
        let build_files = 1
            + usize::from(model.settings_file.is_some())
            + model.catalog_files.len()
            + modules
                .iter()
                .filter(|module| module.build_file.is_some())
                .count();
        let sources = modules
            .iter()
            .map(|module| module.source_sets.len())
            .sum::<usize>();
        let catalogs = modules
            .iter()
            .map(|module| module.catalogs.len())
            .sum::<usize>();
        let dependencies = modules
            .iter()
            .map(|module| module.dependencies.len())
            .sum::<usize>();
        let tasks = modules
            .iter()
            .map(|module| module.tasks.len())
            .sum::<usize>();
        let conflicts = modules
            .iter()
            .flat_map(|module| &module.dependencies)
            .filter(|edge| edge.reason.as_deref() == Some("CONFLICT_RESOLUTION"))
            .count();
        ensure!(
            build_files == 7 && sources == 4 && catalogs > 0 && conflicts > 0 && tasks > 0,
            "Incomplete fixture"
        );
        let all = build_files + modules.len() + sources + catalogs + dependencies + tasks;
        cx.capture_screenshot(self.handle.into())?;
        cx.dispatch_action(self.handle.into(), ShowGradleProjects);
        wait_for(cx, 10, "the Gradle view", |cx| {
            Ok(view::ready(self.workspace.read(cx), cx))
        })?;
        // The compact layout is measured by a canvas during the first frame.
        cx.capture_screenshot(self.handle.into())?;
        self.capture("01-overview", cx)?;
        self.check(all, None, cx)?;
        for (count, name) in [
            (build_files, "02-build"),
            (modules.len(), "03-modules"),
            (sources, "04-sources"),
            (catalogs, "05-catalogs"),
        ] {
            cx.simulate_keystrokes(self.handle.into(), "right");
            self.check(count, None, cx)?;
            self.capture(name, cx)?;
        }
        let version_alias = "libs.versions.commons.app";
        self.search(version_alias, modules.len(), cx)?;
        self.capture("05a-version-search", cx)?;
        self.clear(cx);
        cx.simulate_keystrokes(self.handle.into(), "right");
        self.check(dependencies, None, cx)?;
        self.capture("06-dependencies", cx)?;
        self.search("CONFLICT_RESOLUTION", conflicts, cx)?;
        self.capture("07-conflicts", cx)?;
        self.clear(cx);
        self.search("assetDependencies", 1, cx)?;
        self.capture("08-custom-configuration", cx)?;
        self.clear(cx);
        cx.simulate_keystrokes(self.handle.into(), "right");
        self.check(tasks, None, cx)?;
        self.search(":assets:bundleAssets", 1, cx)?;
        self.capture("09-task-search", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "down");
        self.check(1, Some(":assets:bundleAssets"), cx)?;
        self.capture("10-task-selected", cx)?;
        self.clear(cx);
        self.search(":assets:noSuchTask", 0, cx)?;
        self.capture("11-no-results", cx)?;
        self.clear(cx);
        if model
            .test_tasks
            .iter()
            .any(|binding| binding.task == ":app:test")
        {
            cx.simulate_keystrokes(self.handle.into(), "right");
            self.check(model.test_tasks.len(), None, cx)?;
            self.search(":app:test", 1, cx)?;
            cx.simulate_keystrokes(self.handle.into(), "down enter");
            self.check(3, None, cx)?;
            self.capture("11a-test-targets", cx)?;
            self.search("usesFallbackRecipient", 1, cx)?;
            cx.simulate_keystrokes(self.handle.into(), "down");
            self.capture("11b-method-selection", cx)?;
            self.clear(cx);
            cx.simulate_keystrokes(self.handle.into(), "escape left");
            self.check(tasks, None, cx)?;
        }
        cx.simulate_keystrokes(self.handle.into(), "left left left left left");
        self.check(build_files, None, cx)?;
        let file = "app/build.gradle.kts";
        self.search(file, 1, cx)?;
        self.capture("12-build-search", cx)?;
        // Only activate a known build-file row. The visual driver never grants
        // import or execution consent and has no native prompt responder.
        cx.simulate_keystrokes(self.handle.into(), "enter");
        wait_for(cx, 10, "the application build script", |cx| {
            Ok(selected(
                self.workspace.read(cx),
                &model.root.join(file),
                lsp::Position::new(0, 0),
                "",
                cx,
            )
            .map(|_| ()))
        })?;
        self.capture("13-build-editor", cx)?;
        let metrics = json!({
            "compact": self.compact,
            "modules": modules.len(),
            "sources": sources,
            "catalogs": catalogs,
            "version_alias": version_alias,
            "dependencies": dependencies,
            "conflicts": conflicts,
            "tasks": tasks,
            "wrapper": model.wrapper,
            "gradle": model.gradle_version,
            "jvm": model.jvm_version,
            "custom_configuration": "assetDependencies",
            "selected_task": ":assets:bundleAssets",
            "build_script": file,
        });
        fs::write(
            self.output.join("metrics.json"),
            serde_json::to_vec_pretty(&metrics)?,
        )?;
        Ok(())
    }
}
