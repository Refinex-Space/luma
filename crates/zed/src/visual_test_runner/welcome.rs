use super::*;
use anyhow::ensure;
use theme::ActiveTheme as _;

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("welcome-dark") || output.ends_with("welcome-light")
}

fn local_project(app: &AppState, cx: &mut App) -> Entity<Project> {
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
}

fn open(
    app: Arc<AppState>,
    project: Entity<Project>,
    id: Option<workspace::WorkspaceId>,
    width: f32,
    height: f32,
    cx: &mut VisualTestAppContext,
) -> Result<WindowHandle<MultiWorkspace>> {
    open_visual_window(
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
            let workspace = cx.new(|cx| Workspace::new(id, project, app, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )
}

fn create_history(app: &Arc<AppState>, cx: &mut VisualTestAppContext) -> Result<()> {
    let db = cx.update(|cx| workspace::WorkspaceDb::global(cx));
    for directory in [
        "/Work/commerce/order-service",
        "/Work/sandbox/order-service",
        "/Work/billing/invoice-api",
        "/Work/retired/checkout",
        "/Work/platform/infrastructure/integrations/persistence/transaction-event-stream",
        "/Work/storefront",
        "/Work/logistics/配送服务",
    ] {
        let path = Path::new(directory);
        let project = cx.update(|cx| local_project(app, cx));
        cx.foreground_executor.block_test(app.fs.create_dir(path))?;
        let project = add_visual_worktree(project, path, cx)?;
        cx.background_executor.allow_parking();
        let id = cx.foreground_executor.block_test(db.next_id());
        cx.background_executor.forbid_parking();
        let handle = open(app.clone(), project, Some(id?), 920., 600., cx)?;
        let flush = handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.flush_serialization(window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        cx.foreground_executor.block_test(flush);
        cx.background_executor.forbid_parking();
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
    }
    cx.foreground_executor.block_test(app.fs.rename(
        Path::new("/Work/retired/checkout"),
        Path::new("/Work/retired/archived-checkout"),
        Default::default(),
    ))?;
    cx.run_until_parked();
    Ok(())
}

fn capture(
    handle: WindowHandle<MultiWorkspace>,
    directory: &Path,
    label: &str,
    focus: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    for _ in 0..3 {
        handle.update(cx, |_, window, cx| {
            window.simulate_next_frame(cx);
            window.refresh();
        })?;
        cx.run_until_parked();
    }
    handle.update(cx, |_, window, cx| {
        let contexts = window.context_stack();
        ensure!(!window.is_window_active(), "Unexpected activation");
        if label == "10-customize" || label == "11-projects" {
            let scale = window.scale_factor();
            let narrow = window.viewport_size().width < px(600.);
            let center = match (narrow, label == "10-customize") {
                (true, true) => point(px(148.), px(63.)),
                (true, false) => point(px(77.), px(63.)),
                (false, true) => point(px(100.), px(157.)),
                (false, false) => point(px(100.), px(121.)),
            };
            let active = gpui::Background::from(cx.theme().status().info_background);
            ensure!(
                window.painted_quads().iter().any(|quad| {
                    quad.background == active
                        && quad
                            .bounds
                            .map(|coord| px(coord.0 / scale))
                            .contains(&center)
                }),
                "The expected welcome section was not selected"
            );
        }
        if matches!(
            label,
            "05-recent" | "06-filter" | "07-next" | "08-empty-search" | "09-reset"
        ) {
            let selection = gpui::Background::from(cx.theme().colors().ghost_element_selected);
            let scale = window.scale_factor();
            let viewport = window.viewport_size();
            let row = window
                .painted_quads()
                .into_iter()
                .filter(|quad| quad.background == selection)
                .map(|quad| quad.bounds.map(|coordinate| px(coordinate.0 / scale)))
                .find(|bounds| {
                    bounds.size.width > viewport.width * 0.45 && bounds.size.height > px(24.)
                });
            if label == "08-empty-search" {
                ensure!(row.is_none(), "Empty results retained a selected project");
            } else {
                let bounds = row.context("Selected project did not render")?;
                ensure!(
                    bounds.top() >= px(0.) && bounds.bottom() <= viewport.height,
                    "Selected project is outside the viewport"
                );
                println!("Project selection {bounds:?}");
            }
        }
        println!(
            "Capture {label} {:?} active=false {contexts:?}",
            window.viewport_size()
        );
        ensure!(
            contexts.iter().any(|context| context.contains(focus)),
            "Expected {focus}"
        );
        anyhow::Ok(())
    })??;
    std::fs::create_dir_all(directory)?;
    let mut output = tempfile::NamedTempFile::new_in(directory)?;
    cx.capture_screenshot(handle.into())?
        .write_to(&mut output, image::ImageFormat::Png)?;
    output.persist(directory.join(format!("{label}.png")))?;
    Ok(())
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("welcome-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    let settings = serde_json::json!({
        "theme": theme, "ui_language":locale, "load_direnv":"disabled",
        "git":{"auto_fetch":{"enabled":false}}, "code_quality":{"automatic":false},
        "title_bar":{"show_sign_in":false}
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
        project::trusted_worktrees::init(Default::default(), cx);
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    ensure!(app.fs.is_fake());
    let modes = [("wide", 1040., 704.), ("narrow", 480., 632.)];
    for (view, width, height) in modes {
        let project = cx.update(|cx| local_project(&app, cx));
        let handle = open(app.clone(), project, None, width, height, cx)?;
        let directory = output.join(view);
        cx.run_until_parked();
        capture(handle, &directory, "01-empty", "Welcome", cx)?;
        let (create, customize) = if view == "wide" {
            (point(px(484.), px(380.)), point(px(100.), px(157.)))
        } else {
            (point(px(170.), px(370.)), point(px(148.), px(63.)))
        };
        cx.simulate_click(handle.into(), create, Modifiers::none());
        cx.run_until_parked();
        capture(handle, &directory, "02-create", "NewProject", cx)?;
        cx.simulate_keystrokes(handle.into(), "cmd-a");
        cx.simulate_input(handle.into(), "../outside");
        cx.simulate_keystrokes(handle.into(), "enter");
        capture(handle, &directory, "03-invalid", "NewProject", cx)?;
        cx.simulate_keystrokes(handle.into(), "escape");
        capture(handle, &directory, "04-cancel", "Welcome", cx)?;
        cx.simulate_click(handle.into(), customize, Modifiers::none());
        cx.simulate_mouse_move(
            handle.into(),
            point(px(width - 80.), px(height - 80.)),
            None,
            Modifiers::none(),
        );
        capture(handle, &directory, "10-customize", "Welcome", cx)?;
        cx.simulate_keystrokes(handle.into(), "escape");
        capture(handle, &directory, "11-projects", "Welcome", cx)?;
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
    }
    create_history(&app, cx)?;
    for (view, width, height) in modes {
        let project = cx.update(|cx| local_project(&app, cx));
        let handle = open(app.clone(), project, None, width, height, cx)?;
        let directory = output.join(view);
        cx.run_until_parked();
        capture(handle, &directory, "05-recent", "Welcome", cx)?;
        cx.simulate_keystrokes(handle.into(), "cmd-f");
        cx.simulate_input(handle.into(), "order");
        capture(handle, &directory, "06-filter", "Editor", cx)?;
        cx.simulate_keystrokes(handle.into(), "down");
        capture(handle, &directory, "07-next", "Welcome", cx)?;
        cx.simulate_keystrokes(handle.into(), "cmd-a");
        cx.simulate_input(handle.into(), "unmatched");
        capture(handle, &directory, "08-empty-search", "Editor", cx)?;
        cx.simulate_keystrokes(handle.into(), "escape");
        capture(handle, &directory, "09-reset", "Welcome", cx)?;
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
    }
    Ok(())
}
