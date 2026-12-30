//! Reopen a snapshot written by another process in the same private workspace.
use super::{
    add_visual_worktree, open_visual_window, run_visual_tests,
    spring::{local_java_project, wait_for},
};
use anyhow::{Context as _, Result, ensure};
use debugger_ui::gradle::{self as view, ShowGradleProjects};
use gpui::{
    AppContext as _, Bounds, Focusable as _, VisualTestAppContext, WindowBounds, WindowOptions,
    point, px, size,
};
use project::trusted_worktrees::{PathTrust, TrustedWorktrees};
use serde_json::json;
use std::{env, fs, path::Path, sync::Arc};
use workspace::{AppState, MultiWorkspace, Workspace};

pub(super) fn isolated(output: &Path) -> Result<()> {
    let base = output.parent().context("Missing fixture")?;
    let name = base
        .file_name()
        .and_then(|name| name.to_str())
        .context("Fixture name")?;
    ensure!(
        base.parent() == Some(Path::new("/private/tmp"))
            && env::current_dir()? == base
            && base.canonicalize()? == base
            && (output.ends_with("wide") || output.ends_with("compact"))
    );
    let root = if name.starts_with("luma-t21-reactor-") {
        base.join("reactor")
    } else {
        ensure!(name.starts_with("luma-t22-gradle-") || name.starts_with("luma-t22-sibling-"));
        base.join("work")
    };
    let home = base.join("home");
    ensure!(
        root.canonicalize()? == root
            && home.canonicalize()? == home
            && paths::home_dir() == &home
            && paths::data_dir().starts_with(&home)
            && paths::temp_dir().starts_with(&home)
            && paths::settings_file().starts_with(&home)
            && paths::temp_dir().join("build-models").is_dir()
    );
    fs::create_dir(output)?;
    ui::i18n::init(if output.ends_with("compact") {
        ui::i18n::Locale::SimplifiedChinese
    } else {
        ui::i18n::Locale::English
    });
    run_visual_tests(root, false)
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let maven = root.ends_with("reactor");
    let compact = output.ends_with("compact");
    let shared = root.join("lib/core/build.gradle").is_file();
    cx.update(|cx| -> Result<()> {
        theme_settings::load_user_theme(
            &theme::ThemeRegistry::global(cx),
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        cx.clear_key_bindings();
        for asset in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    let settings = json!({
        "code_quality":{"automatic":false}, "maven":{"auto_import":false,"offline":true},
        "theme":if compact { "Luma Dark" } else { "Luma Light" },
        "ui_language":if compact { "zh-CN" } else { "en" }
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    if maven {
        cx.update(tasks_ui::init);
    } else {
        cx.update(debugger_ui::init);
    }
    let project = local_java_project(&app_state, cx);
    let project = add_visual_worktree(project, root, cx)?;
    let control = root.join(if maven {
        "library/pom.xml"
    } else if shared {
        "lib/core/build.gradle"
    } else {
        "tools/alpha/settings.gradle"
    });
    let (path, store, trust) = wait_for(cx, 10, "build files", |cx| {
        let project = project.read(cx);
        let Some(path) = project.find_project_path(&control, cx) else {
            return Ok(None);
        };
        Ok(project.entry_for_path(&path, cx).map(|_| {
            (
                path,
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx),
            )
        }))
    })?;
    trust.context("Trust store")?.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(path.worktree_id)]
                .into_iter()
                .collect(),
            cx,
        )
    });
    let item = project.clone();
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(if compact { 560. } else { 1280. }), px(780.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, item, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let image = cx.capture_screenshot(handle.into())?;
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist_noclobber(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        cx.read(|cx| {
            let project = project.read(cx);
            ensure!(project.current_gradle_projects(cx).is_empty());
            if let Some(store) = project.maven_store() {
                let store = store.read(cx);
                ensure!(
                    store.running().is_none()
                        && store
                            .roots()
                            .all(|item| item.build.is_none() && item.model.is_none())
                );
            }
            anyhow::Ok(())
        })
    };
    cx.capture_screenshot(handle.into())?;
    if maven {
        wait_for(cx, 10, "Maven snapshot", |cx| {
            Ok(project
                .read(cx)
                .maven_store()
                .and_then(|store| store.read(cx).get(root)?.snapshot.as_ref().map(|_| ())))
        })?;
        let toggle = cx.read(|cx| cx.build_action("Maven::ToggleFocus", None))?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_action(toggle, cx)
        })?;
        capture("01-project", cx)?;
        let panel = cx
            .read(|cx| {
                workspace
                    .read(cx)
                    .right_dock()
                    .read(cx)
                    .visible_panel()
                    .cloned()
            })
            .filter(|panel| panel.persistent_name() == "MavenPanel")
            .context("Maven dock")?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&panel.panel_focus_handle(cx), cx)
        })?;
        cx.simulate_keystrokes(handle.into(), "end right right right");
        capture("02-sources", cx)?;
        cx.simulate_keystrokes(handle.into(), "left down right");
        capture("03-dependencies", cx)?;
        cx.simulate_keystrokes(handle.into(), "right enter");
        capture("04-selection", cx)?;
    } else {
        let check = |count: Option<usize>, cx: &mut VisualTestAppContext| -> Result<()> {
            wait_for(cx, 10, "Gradle snapshot", |cx| {
                let workspace = workspace.read(cx);
                let Some((narrow, found, first)) = view::selection(workspace, cx) else {
                    return Ok(None);
                };
                ensure!(view::ready(workspace, cx).is_none() && found > 0 && first == 0);
                ensure!(
                    count.is_none_or(|expected| expected == found),
                    "Found {found} rows"
                );
                Ok((compact == narrow).then_some(()))
            })
        };
        if shared {
            let open = handle.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_path(path.clone(), None, true, window, cx)
                })
            })?;
            cx.background_executor.allow_parking();
            let opened = cx.foreground_executor.block_test(open);
            cx.background_executor.forbid_parking();
            let editor = opened?
                .downcast::<editor::Editor>()
                .context("Build script")?;
            handle.update(cx, |_, window, cx| {
                window.focus(&editor.focus_handle(cx), cx)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?;
        }
        cx.dispatch_action(handle.into(), ShowGradleProjects);
        cx.run_until_parked();
        cx.capture_screenshot(handle.into())?;
        if shared {
            wait_for(cx, 10, "both Gradle owners", |cx| {
                Ok((view::saved_roots(workspace.read(cx), cx)
                    == [root.join("app"), root.join("peer")])
                .then_some(()))
            })?;
            capture("01-owners", cx)?;
            cx.simulate_keystrokes(handle.into(), if compact { "tab tab" } else { "tab" });
            capture("02-focus", cx)?;
            let keystroke = gpui::Keystroke::parse("enter")?;
            cx.dispatch_keystroke(handle.into(), keystroke.clone());
            cx.simulate_event(handle.into(), gpui::KeyUpEvent { keystroke });
            check(None, cx)?;
            let selected = root.join(if compact { "peer" } else { "app" });
            ensure!(cx.read(|cx| view::saved_roots(workspace.read(cx), cx)) == [selected]);
            capture("03-owner", cx)?;
            cx.simulate_keystrokes(handle.into(), "right");
            check(Some(3), cx)?;
            capture("04-modules", cx)?;
        } else {
            check(None, cx)?;
            cx.simulate_keystrokes(handle.into(), "right");
            check(Some(9), cx)?;
            capture("01-modules", cx)?;
            cx.simulate_keystrokes(handle.into(), "right");
            check(None, cx)?;
            capture("02-sources", cx)?;
            cx.simulate_keystrokes(handle.into(), "right /");
            cx.capture_screenshot(handle.into())?;
            cx.simulate_input(handle.into(), ":north:engine:core");
            check(None, cx)?;
            capture("03-replacement", cx)?;
            cx.simulate_keystrokes(handle.into(), "enter");
            check(None, cx)?;
            capture("04-module", cx)?;
        }
    }
    let load = project.update(cx, |project, cx| project.open_buffer(path, cx));
    cx.background_executor.allow_parking();
    let buffer = cx.foreground_executor.block_test(load)?;
    cx.background_executor.forbid_parking();
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
    capture("05-changed", cx)?;
    cx.read(|cx| {
        if maven {
            let store = project.read(cx).maven_store().context("Maven")?;
            ensure!(
                store
                    .read(cx)
                    .get(root)
                    .context("Reactor")?
                    .snapshot
                    .is_none()
            );
        } else {
            ensure!(view::selection(workspace.read(cx), cx).is_none());
        }
        anyhow::Ok(())
    })?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}
