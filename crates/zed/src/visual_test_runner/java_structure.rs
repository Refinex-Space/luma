use super::*;
use anyhow::ensure;
use gpui::{AnyWindowHandle, FocusHandle, KeyUpEvent, Keystroke};
use project::{
    ProjectPath,
    java_runtime::{JdkRole, jdk_settings},
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use serde_json::{Value, json};
use settings_ui::ProjectStructurePreview;
use std::fs;
use theme::ActiveTheme as _;

struct Scene<'a> {
    workspace: WindowHandle<MultiWorkspace>,
    handle: AnyWindowHandle,
    focus: FocusHandle,
    output: &'a Path,
}

impl Scene<'_> {
    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<ProjectStructurePreview> {
        cx.run_until_parked();
        // Hidden windows have no display link. A popup takes two frames to focus.
        for _ in 0..3 {
            cx.update_window(self.handle, |_, window, cx| {
                ensure!(
                    !window.is_window_active(),
                    "Project Structure acquired OS focus"
                );
                window.simulate_next_frame(cx);
                window.refresh();
                anyhow::Ok(())
            })??;
            cx.run_until_parked();
        }
        spring::wait_for(cx, 12, "project structure scan", |cx| {
            let view = ProjectStructurePreview::read(self.handle, cx)
                .context("Project Structure closed")?;
            Ok((!view.loading).then_some(view))
        })
    }

    fn capture(
        &self,
        name: &str,
        section: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<ProjectStructurePreview> {
        let view = self.settle(cx)?;
        ensure!(
            view.section == section && view.installed == 3,
            "Unexpected state at {name}: {view:?}"
        );
        capture(self.handle, name, self.output, cx)?;
        Ok(view)
    }

    fn activate(&self, stop: usize, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle, |_, window, cx| window.focus(&self.focus, cx))?;
        for _ in 0..stop {
            cx.simulate_keystrokes(self.handle, "tab");
        }
        self.enter(cx)?;
        self.settle(cx)?;
        Ok(())
    }

    fn enter(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let keystroke = Keystroke::parse("enter")?;
        cx.dispatch_keystroke(self.handle, keystroke.clone());
        cx.simulate_event(self.handle, KeyUpEvent { keystroke });
        Ok(())
    }

    fn run(&self, root: &Path, file: ProjectPath, cx: &mut VisualTestAppContext) -> Result<()> {
        let initial = cx.read(jdk_settings);
        self.capture("01-project", "Project", cx)?;
        cx.dispatch_action(
            self.workspace.into(),
            workspace::OpenProjectStructure {
                target: Some(file.clone()),
                ..Default::default()
            },
        );
        self.capture("02-module", "Modules", cx)?;
        self.activate(6, cx)?;
        let view = self.capture("03-maven", "Build tools", cx)?;
        ensure!(
            view.build.as_deref() == Some(root.join("api").as_path()),
            "Wrong Maven root {view:?}"
        );
        ensure!(view.inspected, "Missing cold Maven preflight");
        self.activate(11, cx)?;
        let settings = spring::wait_for(cx, 6, "Maven settings window", |cx| {
            Ok(cx
                .windows()
                .into_iter()
                .find_map(|handle| handle.downcast::<SettingsWindow>()))
        })?;
        for _ in 0..3 {
            cx.update_window(settings.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        settings.read_with(cx, |settings, _| {
            ensure!(
                settings.test_maven_target() == Some(root.join("api").as_path()),
                "Settings opened the wrong reactor"
            );
            anyhow::Ok(())
        })??;
        capture(settings.into(), "03a-maven-settings", self.output, cx)?;
        cx.update_window(settings.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        self.activate(7, cx)?;
        self.capture("04-installed", "Installed JDKs", cx)?;
        self.activate(9, cx)?;
        self.capture("05-problems", "Problems", cx)?;
        self.activate(10, cx)?;
        let repair = self.capture("05a-service", "Build tools", cx)?;
        ensure!(
            repair.repair == Some(JdkRole::Jdtls),
            "Wrong service {repair:?}"
        );
        self.activate(10, cx)?;
        self.capture("05b-candidates", "Build tools", cx)?;
        cx.dispatch_action(self.handle, menu::SelectFirst);
        cx.dispatch_action(self.handle, menu::SelectNext);
        cx.dispatch_action(self.handle, menu::Confirm);
        let draft = self.capture("05c-staged", "Build tools", cx)?;
        ensure!(
            draft.dirty && cx.read(jdk_settings) == initial,
            "Service change was not staged"
        );
        cx.update_window(self.handle, |_, window, cx| window.focus(&self.focus, cx))?;
        cx.simulate_keystrokes(self.handle, "shift-tab shift-tab shift-tab");
        self.enter(cx)?;
        let discarded = self.capture("05d-discarded", "Build tools", cx)?;
        ensure!(
            !discarded.dirty && cx.read(jdk_settings) == initial,
            "Discard did not restore the saved choice"
        );
        let size = cx.update_window(self.handle, |_, window, _| window.viewport_size())?;
        if size.height < px(500.) {
            cx.simulate_event(
                self.handle,
                gpui::ScrollEvent {
                    position: point(size.width * 0.7, size.height * 0.6),
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-165.))),
                    modifiers: Default::default(),
                    touch_phase: gpui::TouchPhase::Moved,
                    source: gpui::ScrollSource::Pointer,
                },
            );
        }
        self.capture("05e-spring-tools", "Build tools", cx)?;
        self.activate(6, cx)?;
        self.activate(10, cx)?;
        self.capture("06-builds", "Build tools", cx)?;
        cx.dispatch_action(self.handle, menu::SelectLast);
        cx.dispatch_action(self.handle, menu::Confirm);
        let view = self.capture("07-gradle", "Build tools", cx)?;
        ensure!(
            view.build.as_deref() == Some(root.join("workers").as_path()),
            "Wrong Gradle root {view:?}"
        );
        ensure!(
            !view.dirty && cx.read(jdk_settings) == initial,
            "Navigation mutated project settings"
        );
        ensure!(view.inspected, "Missing Gradle preflight");
        self.activate(10, cx)?;
        cx.dispatch_action(self.handle, menu::SelectLast);
        cx.dispatch_action(self.handle, menu::SelectPrevious);
        cx.dispatch_action(self.handle, menu::Confirm);
        let wrapper = self.capture("07a-partial-wrapper", "Build tools", cx)?;
        ensure!(
            wrapper.inspected && wrapper.build.as_deref() == Some(root.join("warehouse").as_path()),
            "Incomplete wrapper did not resolve to the expected project"
        );
        self.activate(3, cx)?;
        self.capture("08-overview", "Project", cx)?;
        let project = self
            .workspace
            .read_with(cx, |multi, cx| multi.workspace().read(cx).project().clone())?;
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
            trust.update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(file.worktree_id)]
                        .into_iter()
                        .collect(),
                    cx,
                );
            });
            anyhow::Ok(())
        })?;
        self.capture("09-restricted", "Project", cx)?;
        // The refresh button is disabled until the user grants access.
        self.activate(9, cx)?;
        let dialog = self
            .workspace
            .read_with(cx, |multi, cx| {
                multi
                    .workspace()
                    .read(cx)
                    .active_modal::<workspace::security_modal::SecurityModal>(cx)
            })?
            .context("Missing project trust review")?;
        cx.run_until_parked();
        capture(self.workspace.into(), "10-trust", self.output, cx)?;
        self.workspace.update(cx, |_, window, cx| {
            window.focus(&dialog.focus_handle(cx), cx);
        })?;
        cx.dispatch_action(self.workspace.into(), workspace::ToggleWorktreeSecurity);
        cx.run_until_parked();
        ensure!(
            self.workspace.read_with(cx, |multi, cx| {
                multi
                    .workspace()
                    .read(cx)
                    .active_modal::<workspace::security_modal::SecurityModal>(cx)
                    .is_none()
            })?,
            "Stay in Restricted Mode did not close the review"
        );
        project.read_with(cx, |project, cx| {
            ensure!(
                TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
                "Reviewing project trust changed the grant"
            );
            anyhow::Ok(())
        })?;
        ensure!(
            cx.read(jdk_settings) == initial,
            "Restriction mutated project settings"
        );
        Ok(())
    }
}

pub(super) fn capture(
    handle: AnyWindowHandle,
    name: &str,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    cx.update_window(handle, |_, window, _| {
        ensure!(
            !window.is_window_active(),
            "Window acquired OS focus at {name}"
        );
        window.refresh();
        anyhow::Ok(())
    })??;
    cx.run_until_parked();
    let mut stage = tempfile::NamedTempFile::new_in(output)?;
    cx.capture_screenshot(handle)?
        .write_to(&mut stage, image::ImageFormat::Png)?;
    stage.persist_noclobber(output.join(format!("{name}.png")))?;
    println!("Captured {name} active=false");
    Ok(())
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let (width, height) = if output.ends_with("short") {
        (560., 425.)
    } else if output.ends_with("compact") {
        (688., 584.)
    } else {
        (1060., 710.)
    };
    let dimensions = size(px(width), px(height));
    let mut config: Value = serde_json::from_slice(&fs::read(paths::settings_file())?)?;
    config["theme"] = json!(theme);
    config["ui_language"] = json!(if ui::is_chinese() { "zh-CN" } else { "en" });
    config["git"] = json!({"auto_fetch":{"enabled":false}});
    config["code_quality"] = json!({"automatic":false});
    config["maven"] = json!({"auto_import":false,"offline":true});
    let key = root.to_str().context("Expected a UTF-8 fixture path")?;
    let sdk = config["jdk"]["projects"][key]["sdk"].clone();
    config["jdk"]["projects"][key]["jdtls"] = sdk;
    for directory in ["warehouse", "workers"] {
        fs::create_dir(root.join(directory))?;
        fs::write(root.join(directory).join("settings.gradle.kts"), "")?;
    }
    fs::write(root.join("warehouse/gradlew"), "")?;
    config["gradle_installations"] =
        json!({(root.join("workers").display().to_string()):root.with_file_name("missing-gradle")});
    let spring = root
        .with_file_name("Spring Tools")
        .join("spring-boot-language-server-exec.jar");
    fs::create_dir(spring.parent().context("isolated Spring Tools")?)?;
    fs::write(&spring, [])?;
    config["lsp"]["spring-boot"] = json!({"settings":{"server_jar":spring,"keep":true}});
    let text = serde_json::to_string_pretty(&config)?;
    fs::write(paths::settings_file(), &text)?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&text, cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        settings_ui::set_project_structure_preview_size(dimensions, cx);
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
    let project = spring::local_java_project(&app, cx);
    let project = add_visual_worktree(project, root, cx)?;
    let file = spring::wait_for(cx, 10, "module source", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join("api/src/main/java/Example.java"), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
    cx.update(|cx| {
        let store = project.read(cx).worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(file.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    let workspace = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: dimensions,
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
    workspace.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx)
    })?;
    cx.run_until_parked();
    cx.simulate_keystrokes(workspace.into(), "cmd-;");
    let handle = spring::wait_for(cx, 6, "Project Structure shortcut", |cx| {
        Ok(cx
            .windows()
            .into_iter()
            .find(|handle| ProjectStructurePreview::read(*handle, cx).is_some()))
    })?;
    let focus = cx
        .update_window(handle, |_, window, cx| window.focused(cx))?
        .context("Project Structure lacks focus")?;
    let scene = Scene {
        workspace,
        handle,
        focus,
        output,
    };
    let result = scene.run(root, file, cx);
    for window in [handle, workspace.into()] {
        cx.update_window(window, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
    }
    result
}
