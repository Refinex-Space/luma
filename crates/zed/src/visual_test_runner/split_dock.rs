use super::*;
use anyhow::ensure;
use gpui::{FocusHandle, MouseButton, Pixels, Point};
use theme::ActiveTheme as _;
use workspace::DockStructure;

const WIDTH: f32 = 1190.;
const HEIGHT: f32 = 720.;
const FIND: &str = "FindPanel";
const QUALITY: &str = "CodeQualityPanel";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("split-dark") || output.ends_with("split-light")
}

struct Preview<'a> {
    output: &'a Path,
    handle: WindowHandle<MultiWorkspace>,
    find: FocusHandle,
    quality: FocusHandle,
}

impl<'a> Preview<'a> {
    fn open(
        output: &'a Path,
        width: f32,
        app_state: Arc<AppState>,
        project: Entity<Project>,
        path: project::ProjectPath,
        layout: Option<&DockStructure>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(width), px(HEIGHT)),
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
        let task = handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                git_ui::add_git_log_panel(workspace, window, cx);
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let opened = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = opened?
            .downcast::<editor::Editor>()
            .context("Expected stock editor")?;
        let action = cx.read(|cx| cx.build_action("code_quality::ToggleFocus", None))?;
        handle.update(cx, |_, window, cx| window.dispatch_action(action, cx))?;
        cx.run_until_parked();
        let (find, quality) = handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| -> Result<_> {
                let quality = workspace
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .filter(|panel| panel.persistent_name() == QUALITY)
                    .context("Missing code quality view")?
                    .panel_focus_handle(cx);
                let buffer = editor
                    .read(cx)
                    .active_buffer(cx)
                    .context("Missing stock buffer")?;
                let query = "库存";
                let matches = buffer
                    .read(cx)
                    .text()
                    .match_indices(query)
                    .map(|(offset, _)| {
                        buffer
                            .read(cx)
                            .anchor_range_inside(offset..offset + query.len())
                    })
                    .collect::<Vec<_>>();
                ensure!(matches.len() == 4);
                search::find_panel::show_results(
                    workspace,
                    zed_actions::search::OpenFindInFiles {
                        query: query.to_owned(),
                        ..Default::default()
                    },
                    vec![(buffer, matches)],
                    window,
                    cx,
                );
                let find = workspace
                    .panel::<search::find_panel::FindPanel>(cx)
                    .context("Missing find view")?
                    .focus_handle(cx);
                if let Some(layout) = layout {
                    let data = serde_json::from_slice(&serde_json::to_vec(layout)?)?;
                    workspace.set_dock_structure(data, window, cx);
                    workspace.finish_dock_restoration(cx);
                }
                Ok((find, quality))
            })
        })??;
        Ok(Self {
            output,
            handle,
            find,
            quality,
        })
    }

    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<DockStructure> {
        self.settle(cx)?;
        ensure!(
            self.handle
                .update(cx, |_, window, _| !window.is_window_active())?,
            "The visual fixture unexpectedly acquired OS focus"
        );
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        self.handle.update(cx, |multi, window, cx| {
            let state = multi.workspace().read(cx).capture_dock_state(window, cx);
            println!(
                "Captured {name} {:?} find=(rendered {}, focused {}) quality=(rendered {}, focused {}) {:?}",
                window.viewport_size(),
                self.find.is_rendered(window),
                self.find.contains_focused(window, cx),
                self.quality.is_rendered(window),
                self.quality.contains_focused(window, cx),
                state.bottom
            );
            state
        })
    }

    fn check(
        &self,
        name: &str,
        active: &str,
        visible: [bool; 2],
        cx: &mut VisualTestAppContext,
    ) -> Result<DockStructure> {
        let state = self.capture(name, cx)?;
        ensure!(
            state.bottom.visible && state.bottom.active_panel.as_deref() == Some(active),
            "Unexpected active panel in {name}"
        );
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            let panel = multi
                .workspace()
                .read(cx)
                .bottom_dock()
                .read(cx)
                .visible_panel()
                .context("Missing active panel")?;
            ensure!(panel.persistent_name() == active);
            ensure!(
                panel.panel_focus_handle(cx).contains_focused(window, cx),
                "{active} lacks focus in {name}"
            );
            ensure!(
                [
                    self.find.is_rendered(window),
                    self.quality.is_rendered(window)
                ] == visible,
                "Unexpected rendered views in {name}"
            );
            Ok(())
        })??;
        Ok(state)
    }

    fn divider(&self, cx: &mut VisualTestAppContext) -> Result<Bounds<Pixels>> {
        self.handle.update(cx, |multi, window, cx| -> Result<_> {
            let split = multi
                .workspace()
                .read(cx)
                .capture_dock_state(window, cx)
                .bottom
                .split
                .context("Missing bottom groups")?;
            // The native runner exposes Metal paint quads but not TestWindow's debug selectors.
            let scale = window.scale_factor();
            let (marker, region) = window
                .painted_quads()
                .into_iter()
                .find_map(|quad| {
                    let bounds = quad.bounds.map(|value| px(value.0 / scale));
                    if bounds.size.width != px(1.)
                        || bounds.size.height < px(150.)
                        || bounds.top() < px(250.)
                        || (bounds.center().x - px(WIDTH / 2.)).abs() > px(WIDTH * 0.25)
                    {
                        return None;
                    }
                    Some((
                        bounds,
                        quad.content_mask.bounds.map(|value| px(value.0 / scale)),
                    ))
                })
                .context("Missing painted splitter")?;
            let measured = (marker.center().x - region.left()) / region.size.width;
            println!("Divider {marker:?} in {region:?}, measured proportion {measured:.4}");
            ensure!(
                (split.proportion - measured).abs() < 0.003,
                "Saved and painted proportions differ"
            );
            Ok(marker)
        })?
    }

    fn menu(
        &self,
        button: Point<Pixels>,
        keys: &str,
        name: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let handle = self.handle.into();
        cx.simulate_mouse_down(handle, button, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(handle, button, MouseButton::Right, Modifiers::none());
        self.settle(cx)?;
        cx.simulate_keystrokes(handle, keys);
        self.capture(name, cx)?;
        cx.simulate_keystrokes(handle, "enter");
        self.settle(cx)
    }

    fn split_sidebar(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let (workspace, context) = self.handle.update(cx, |multi, window, cx| {
            (multi.workspace().downgrade(), window.to_async(cx))
        })?;
        let project = cx
            .foreground_executor
            .block_test(ProjectPanel::load(workspace.clone(), context.clone()))?;
        let outline = cx
            .foreground_executor
            .block_test(outline_panel::OutlinePanel::load(workspace, context))?;
        self.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.add_panel(project.clone(), window, cx);
                workspace.add_panel(outline.clone(), window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
            });
        })?;
        self.settle(cx)?;
        let button = point(px(17.), px(85.));
        self.menu(button, "home down", "16-move-lower", cx)?;
        let split = self
            .capture("17-vertical", cx)?
            .left
            .split
            .context("Expected vertical groups")?;
        println!("Left dock {split:?}");
        ensure!(
            split.primary.as_deref() == Some("Project Panel")
                && split.secondary.as_deref() == Some("Outline Panel")
                && split.primary_open
                && split.secondary_open
                && split.active_secondary
        );
        self.handle.update(cx, |_, window, cx| -> Result<()> {
            ensure!(project.focus_handle(cx).is_rendered(window));
            ensure!(outline.focus_handle(cx).contains_focused(window, cx));
            ensure!(self.find.is_rendered(window) && !self.quality.is_rendered(window));
            Ok(())
        })?
    }

    fn close(self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle
            .update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        Ok(())
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme_name = if output.ends_with("split-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    std::fs::create_dir_all(output)?;
    let root = root.join("warehouse");
    std::fs::create_dir_all(&root)?;
    let file = root.join("stock.txt");
    std::fs::write(
        &file,
        "仓库调拨规则\n\n创建订单时预留库存\n发货前核对可用库存\n订单取消后释放库存\n\n每日同步各仓库的库存变动\n",
    )?;
    let settings = serde_json::json!({
        "theme": theme_name, "ui_language": "zh-CN",
        "code_quality": {"automatic": false}, "load_direnv": "disabled",
        "title_bar": {"show_sign_in": false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme_name)?);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        diagnostics::init(cx);
        project::trusted_worktrees::init(Default::default(), cx);
        // Supplying an empty CLI environment prevents lazy shell environment discovery.
        Ok(Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            project::LocalProjectFlags {
                init_worktree_trust: false,
                watch_global_configs: false,
            },
            cx,
        ))
    })?;
    let project = add_visual_worktree(project, &root, cx)?;
    let path = spring::wait_for(cx, 10, "stock.txt", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(&file, cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
    let open = |width, layout: Option<&DockStructure>, cx: &mut VisualTestAppContext| {
        Preview::open(
            output,
            width,
            app_state.clone(),
            project.clone(),
            path.clone(),
            layout,
            cx,
        )
    };
    let wide = open(WIDTH, None, cx)?;
    let handle = wide.handle.into();
    let quality = point(px(17.), px(HEIGHT - 78.));
    let find = point(px(17.), px(HEIGHT - 46.));
    let git = point(px(17.), px(HEIGHT - 110.));
    wide.check("01-results", FIND, [true, false], cx)?;
    ensure!(cx.read(|cx| cx.theme().name.as_ref() == theme_name));
    // The first menu row changes button placement, independently of the dock group.
    wide.menu(quality, "home down", "02-move-right", cx)?;
    let pair = wide.check("03-split", QUALITY, [true, true], cx)?;
    let split = pair.bottom.split.context("Expected two groups")?;
    ensure!(split.primary.as_deref() == Some(FIND) && split.secondary.as_deref() == Some(QUALITY));
    let start = wide.divider(cx)?.center();
    let divider = |offset| start + point(px(offset), px(0.));
    cx.simulate_mouse_down(handle, divider(0.), MouseButton::Left, Modifiers::none());
    for offset in [10., 60., 122.] {
        cx.simulate_mouse_move(
            handle,
            divider(offset),
            MouseButton::Left,
            Modifiers::none(),
        );
        wide.settle(cx)?;
    }
    cx.simulate_mouse_up(handle, divider(122.), MouseButton::Left, Modifiers::none());
    let dragged = wide.capture("04-dragged", cx)?;
    let proportion = dragged
        .bottom
        .split
        .context("Missing resized split")?
        .proportion;
    ensure!(
        (0.58..0.64).contains(&proportion),
        "Drag left the ratio at {proportion}"
    );
    let resized = wide.divider(cx)?;
    ensure!((resized.center().x - divider(122.).x).abs() <= px(1.));
    cx.simulate_click(handle, resized.center(), Modifiers::none());
    cx.simulate_keystrokes(handle, "left");
    let nudged = wide.capture("04a-keyboard", cx)?;
    ensure!(
        nudged
            .bottom
            .split
            .is_some_and(|split| (split.proportion - (proportion - 0.05)).abs() < 0.001)
    );
    ensure!(wide.divider(cx)?.center().x < resized.center().x);
    cx.simulate_keystrokes(handle, "right escape");
    wide.check("04b-focus-returned", QUALITY, [true, true], cx)?;
    ensure!(wide.divider(cx)? == resized);
    cx.simulate_click(handle, git, Modifiers::none());
    wide.check("05-other-tab", "GitLogPanel", [false, true], cx)?;
    cx.simulate_click(handle, find, Modifiers::none());
    wide.check("06-find-focused", FIND, [true, true], cx)?;
    let before_swap = wide.divider(cx)?;
    wide.menu(find, "home down down", "07-swap-menu", cx)?;
    let saved = wide.check("08-swapped", FIND, [true, true], cx)?;
    let swapped = saved
        .bottom
        .split
        .as_ref()
        .context("Missing swapped split")?;
    ensure!(
        swapped.primary.as_deref() == Some(QUALITY)
            && swapped.secondary.as_deref() == Some(FIND)
            && (swapped.proportion + proportion - 1.).abs() < 0.001
    );
    let after_swap = wide.divider(cx)?;
    ensure!(
        before_swap.size == after_swap.size
            && before_swap.top() == after_swap.top()
            && (before_swap.center().x + after_swap.center().x - px(WIDTH)).abs() <= px(1.),
        "Swapping groups changed their dimensions"
    );
    let zoom = |top| point(px(WIDTH - 78.), top + px(15.));
    cx.simulate_click(handle, zoom(after_swap.top()), Modifiers::none());
    ensure!(
        wide.check("08a-maximized", FIND, [true, false], cx)?
            .bottom
            .zoom
    );
    cx.simulate_click(handle, zoom(px(42.)), Modifiers::none());
    ensure!(wide.check("08b-unzoomed", FIND, [true, true], cx)?.bottom == saved.bottom);
    ensure!(wide.divider(cx)? == after_swap);
    cx.simulate_click(
        handle,
        point(px(140.), after_swap.top() + px(48.)),
        Modifiers::none(),
    );
    wide.check("08c-quality-filter", QUALITY, [true, true], cx)?;
    ensure!(
        after_swap == wide.divider(cx)?,
        "Focusing the issue filter moved the dock"
    );
    cx.simulate_click(
        handle,
        after_swap.origin + point(px(58.), px(15.)),
        Modifiers::none(),
    );
    ensure!(wide.check("08d-find-tab", FIND, [true, true], cx)?.bottom == saved.bottom);
    ensure!(
        after_swap == wide.divider(cx)?,
        "Focusing the Find tab moved the dock"
    );
    wide.menu(find, "home down down down", "09-merge-menu", cx)?;
    ensure!(
        wide.check("10-merged", FIND, [true, false], cx)?
            .bottom
            .split
            .is_none()
    );
    wide.close(cx)?;
    let narrow = open(452., Some(&saved), cx)?;
    let collapsed = narrow.check("11-narrow", FIND, [true, false], cx)?;
    ensure!(collapsed.bottom == saved.bottom);
    narrow.close(cx)?;
    let wide = open(WIDTH, Some(&collapsed), cx)?;
    let restored = wide.check("12-restored", FIND, [true, true], cx)?;
    ensure!(restored.bottom == saved.bottom);
    ensure!(wide.divider(cx)? == after_swap);
    cx.simulate_click(wide.handle.into(), quality, Modifiers::none());
    let closed = wide.check("13-closed", FIND, [true, false], cx)?;
    ensure!(
        closed
            .bottom
            .split
            .as_ref()
            .is_some_and(|split| !split.primary_open && split.secondary_open)
    );
    wide.close(cx)?;
    let narrow = open(452., Some(&closed), cx)?;
    ensure!(
        narrow
            .check("14-narrow-closed", FIND, [true, false], cx)?
            .bottom
            == closed.bottom
    );
    narrow.close(cx)?;
    let wide = open(WIDTH, Some(&closed), cx)?;
    ensure!(
        wide.check("15-wide-closed", FIND, [true, false], cx)?
            .bottom
            == closed.bottom
    );
    wide.split_sidebar(cx)?;
    wide.close(cx)
}
