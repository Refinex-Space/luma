use super::*;
use editor::{Editor, SelectionEffects};
use terminal_view::terminal_panel::TerminalPanel;
use workspace::Item as _;

pub(super) fn options() -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1020.), px(634.)),
        })),
        focus: false,
        show: false,
        ..Default::default()
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    std::fs::create_dir_all(output)?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(r#"{"theme":"Luma Dark","project_panel":{"auto_reveal_entries":true},"ui_language":"zh-CN"}"#,cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get("Luma Dark")?);
        project::trusted_worktrees::init(Default::default(), cx);
        cx.observe_new(|workspace: &mut Workspace, window, cx| {
            let Some(window) = window else {
                return;
            };
            let terminal = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
            workspace.add_panel(terminal, window, cx);
            let task = cx.spawn_in(window, async move |workspace, cx| {
                let project = ProjectPanel::load(workspace.clone(), cx.clone()).await?;
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.add_panel(project, window, cx)
                })?;
                Ok(())
            });
            workspace.set_panels_task(task);
        })
        .detach();
        Ok(())
    })?;
    let state = app_state;
    let base = root.join("orders");
    let moving = root.join("inventory");
    for (path, name) in [(&base, "orders"), (&moving, "inventory")] {
        std::fs::create_dir_all(path.join("src"))?;
        std::fs::write(
            path.join("src/main.rs"),
            format!("fn main() {{\n    println!(\"{name}\");\n}}\n"),
        )?;
    }
    let orders = create_project_with_worktree(&base, &state, cx)?;
    let inventory = create_project_with_worktree(&moving, &state, cx)?;
    let key = cx.read(|cx| inventory.read(cx).project_group_key(cx));
    let source = open_visual_window(cx, options(), move |window, cx| {
        let first = cx.new(|cx| Workspace::new(None, orders, state.clone(), window, cx));
        let second = cx.new(|cx| Workspace::new(None, inventory, state, window, cx));
        cx.new(|cx| {
            let mut multi = MultiWorkspace::new(first, window, cx);
            multi.retain_active_workspace(cx);
            multi.activate(second, None, window, cx);
            multi.retain_active_workspace(cx);
            multi
        })
    })?;
    cx.background_executor.allow_parking();
    let members = source.read_with(&*cx, |multi, _| {
        multi.workspaces().cloned().collect::<Vec<_>>()
    })?;
    for (member, path) in members.iter().zip([&base, &moving]) {
        if let Some(task) = member.update(cx, |workspace, _| workspace.take_panels_task()) {
            cx.foreground_executor.block_test(task)?;
        }
        let file = member
            .read_with(&*cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .find_project_path(path.join("src/main.rs"), cx)
            })
            .context("missing main.rs")?;
        let task = source.update(cx, |_, window, cx| {
            member.update(cx, |workspace, cx| {
                workspace.open_panel::<ProjectPanel>(window, cx);
                workspace.open_path(file, None, true, window, cx)
            })
        })?;
        let editor = cx
            .foreground_executor
            .block_test(task)?
            .downcast::<Editor>()
            .context("missing editor")?;
        if path == &moving {
            source.update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.insert("const RESERVED_UNITS: usize = 24;\n\n", window, cx);
                    editor.change_selections(
                        SelectionEffects::default(),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([
                                language::Point::new(0, 6)..language::Point::new(0, 20)
                            ])
                        },
                    );
                });
                member
                    .read(cx)
                    .active_pane()
                    .clone()
                    .update(cx, |pane, _| pane.set_pinned_count(1));
                window.focus(&editor.focus_handle(cx), cx);
            })?;
        }
    }
    let capture = |handle: WindowHandle<MultiWorkspace>,
                   name: &str,
                   cx: &mut VisualTestAppContext|
     -> Result<()> {
        cx.run_until_parked();
        handle.update(cx, |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        Ok(())
    };
    capture(source, "01-before", cx)?;
    let moved = source.update(cx, |multi, window, cx| {
        multi.test_move_project_in_background(&key, window, cx)
    })?;
    cx.foreground_executor.block_test(moved)?;
    cx.run_until_parked();
    let target = cx
        .read(|cx| workspace::workspace_windows(cx).find(|handle| *handle != source))
        .context("missing destination")?;
    for (handle, path, dirty) in [(source, &base, false), (target, &moving, true)] {
        handle.read_with(&*cx, |multi, cx| -> Result<()> {
            anyhow::ensure!(multi.workspaces().count() == 1);
            let workspace = multi.workspace().read(cx);
            anyhow::ensure!(
                workspace
                    .root_paths(cx)
                    .first()
                    .is_some_and(|root| root.as_ref() == path)
            );
            let panel = workspace
                .panel::<ProjectPanel>(cx)
                .context("missing project panel")?;
            let selected = panel
                .read(cx)
                .selected_entry_project_path(cx)
                .context("missing project selection")?;
            anyhow::ensure!(workspace.active_project_path(cx) == Some(selected));
            let editor = workspace.active_item_as::<Editor>(cx).context("lost tab")?;
            anyhow::ensure!(editor.read(cx).is_dirty(cx) == dirty);
            anyhow::ensure!(editor.read(cx).text(cx).contains("RESERVED_UNITS") == dirty);
            anyhow::ensure!(workspace.active_pane().read(cx).pinned_count() == usize::from(dirty));
            Ok(())
        })??;
        anyhow::ensure!(
            !std::fs::read_to_string(path.join("src/main.rs"))?.contains("RESERVED_UNITS")
        );
    }
    capture(source, "02-source", cx)?;
    capture(target, "03-destination", cx)?;
    cx.background_executor.forbid_parking();
    Ok(())
}
