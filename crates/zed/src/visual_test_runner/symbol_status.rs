use super::*;
use anyhow::ensure;
use fs::Fs as _;
use gpui::FocusHandle;
use project::{
    symbol_index::{RootIndexState, RootIndexState::*, SymbolIndex},
    trusted_worktrees::TrustedWorktrees,
};
use serde_json::json;
use theme::ActiveTheme as _;

const FILE: &str = "/warehouse/src/inventory.rs";
const MISSING: [&str; 2] = ["/billing/payment.rs", "/catalog/price.rs"];
const SOURCE: &str = r#"pub struct Inventory {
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
}
"#;

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("symbols-dark") || output.ends_with("symbols-light")
}

struct Preview<'a> {
    output: &'a Path,
    handle: WindowHandle<MultiWorkspace>,
    editor: FocusHandle,
}

impl<'a> Preview<'a> {
    fn open(
        output: &'a Path,
        dimensions: (f32, f32),
        project: Entity<Project>,
        app_state: Arc<AppState>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let file = cx
            .read(|cx| project.read(cx).find_project_path(FILE, cx))
            .context("Missing inventory")?;
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(dimensions.0), px(dimensions.1)),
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
            (multi.workspace().clone(), window.to_async(cx))
        })?;
        let panel = cx
            .foreground_executor
            .block_test(ProjectPanel::load(workspace.downgrade(), context))?;
        let open = handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let file_name =
                    cx.new(|_| workspace::active_file_name::ActiveFileName::new(workspace));
                let cursor =
                    cx.new(|_| go_to_line::cursor_position::CursorPosition::new(workspace));
                let activity = activity_indicator::ActivityIndicator::new(workspace, window, cx);
                let diagnostics =
                    cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
                workspace.status_bar().update(cx, |bar, cx| {
                    bar.add_left_item(file_name, window, cx);
                    bar.add_right_item(cursor, window, cx);
                    bar.add_right_item(activity, window, cx);
                    bar.add_right_item(diagnostics, window, cx);
                });
                workspace.add_panel(panel, window, cx);
                if dimensions.0 > 600. {
                    workspace.open_panel::<ProjectPanel>(window, cx);
                } else {
                    workspace.close_panel::<ProjectPanel>(window, cx);
                }
                workspace.open_path(file, None, true, window, cx)
            })
        })?;
        let editor = cx
            .foreground_executor
            .block_test(open)?
            .downcast::<editor::Editor>()
            .context("Expected Rust editor")?;
        let editor = handle.update(cx, |_, window, cx| {
            let focus = editor.focus_handle(cx);
            window.focus(&focus, cx);
            focus
        })?;
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(800));
        Ok(Self {
            output,
            handle,
            editor,
        })
    }

    fn capture(&self, name: &str, menu: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        let viewport = self.handle.update(cx, |_, window, cx| -> Result<_> {
            ensure!(!window.is_window_active(), "Preview acquired system focus");
            ensure!(
                self.editor.contains_focused(window, cx) != menu,
                "Unexpected focus in {name}"
            );
            Ok(window.viewport_size())
        })??;
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!(
            "Captured {name} {viewport:?} menu={menu} editor={} active=false",
            !menu
        );
        Ok(())
    }

    fn tasks(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let viewport = self
            .handle
            .update(cx, |_, window, _| window.viewport_size())?;
        let trigger = point(viewport.width - px(78.), viewport.height - px(16.));
        cx.simulate_click(self.handle.into(), trigger, Modifiers::none());
        self.capture(name, true, cx)
    }

    fn confirm(&self, cx: &mut VisualTestAppContext) {
        cx.simulate_keystrokes(self.handle.into(), "home enter");
        cx.advance_clock(Duration::from_millis(800));
        cx.run_until_parked();
    }

    fn close(self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle
            .update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        Ok(())
    }
}

pub(super) fn preview(
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("symbols-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    std::fs::create_dir_all(output)?;
    let settings = json!({
        "theme":theme, "ui_language":"zh-CN", "load_direnv":"disabled",
        "enable_language_server":false, "code_quality":{"automatic":false},
        "title_bar":{"show_sign_in":false}, "project_panel":{"default_width":210}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    let mut orders = json!({"z_pending.rs":"struct Invoice;"});
    for number in 0..16 {
        orders[format!("item_{number}.rs")] = json!(format!("struct Item{number};"));
    }
    for (root, files) in [
        ("/warehouse", json!({"src":{"inventory.rs":SOURCE}})),
        ("/orders", orders),
        ("/shipping", json!({"delivery.rs":"struct Delivery;"})),
        ("/billing", json!({"payment.rs":"struct Payment;"})),
        (
            "/catalog",
            json!({"price.rs":"struct Price;","sku.rs":"struct Sku;"}),
        ),
    ] {
        cx.foreground_executor
            .block_test(fs.insert_tree(root, files));
    }
    app_state.languages.add(language::rust_lang());
    let mut project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        diagnostics::init(cx);
        project::trusted_worktrees::init(Default::default(), cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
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
    for root in ["/warehouse", "/orders", "/shipping", "/billing", "/catalog"] {
        project = add_visual_worktree(project, Path::new(root), cx)?;
    }
    // Hold the watcher between enumeration and loading to exercise real read
    // failures without deleting anything outside the in-memory filesystem.
    fs.pause_events();
    for path in MISSING {
        cx.foreground_executor
            .block_test(fs.remove_file(Path::new(path), Default::default()))?;
    }
    fs.before_load_bytes("/orders/z_pending.rs", Box::pin(futures::future::pending()));
    let (release, blocked) = futures::channel::oneshot::channel();
    fs.before_load_bytes(
        "/shipping/delivery.rs",
        Box::pin(async move {
            blocked.await.expect("release shipping");
        }),
    );
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    let check = |expected: [RootIndexState; 5], cx: &VisualTestAppContext| -> Result<()> {
        let roots = index.read_with(cx, |index, _| index.roots());
        let (restricted, servers) = cx.read(|cx| {
            let project = project.read(cx);
            let restricted = TrustedWorktrees::try_get_global(cx).map(|trust| {
                trust
                    .read(cx)
                    .restricted_worktrees(&project.worktree_store(), cx)
                    .len()
            });
            (restricted, project.language_server_statuses(cx).count())
        });
        println!("{theme} restricted={restricted:?} servers={servers} {roots:?}");
        ensure!(restricted == Some(5) && servers == 0);
        ensure!(
            roots.iter().map(|root| root.state).eq(expected),
            "Unexpected root states"
        );
        ensure!(roots.iter().all(|root| match root.state {
            Partial if root.progress.building =>
                root.progress.total == 17 && root.progress.parsed == 16,
            Partial | Failed => root.progress.skipped == 1,
            Ready => root.progress.declarations > 0,
            Scanning => root.progress.building,
            Cancelled => !root.progress.building,
        }));
        Ok(())
    };
    let wide = Preview::open(output, (980., 580.), project.clone(), app_state.clone(), cx)?;
    ensure!(cx.read(|cx| cx.theme().name.as_ref() == theme));
    check([Ready, Partial, Scanning, Failed, Partial], cx)?;
    wide.capture("01-progress", false, cx)?;
    wide.tasks("02-roots", cx)?;
    wide.confirm(cx);
    check([Ready, Cancelled, Scanning, Failed, Partial], cx)?;
    wide.capture("03-cancelled", false, cx)?;
    wide.tasks("04-retry", cx)?;
    wide.confirm(cx);
    check([Ready, Ready, Scanning, Failed, Partial], cx)?;
    wide.capture("05-retried", false, cx)?;
    wide.close(cx)?;
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("Shipping read was dropped"))?;
    for path in MISSING {
        cx.foreground_executor
            .block_test(fs.insert_file(path, b"struct Restored;".to_vec()));
    }
    let narrow = Preview::open(output, (480., 360.), project.clone(), app_state, cx)?;
    ensure!(cx.update(|cx| SymbolIndex::shared(project.clone(), cx)) == index);
    check([Ready, Ready, Ready, Failed, Partial], cx)?;
    narrow.capture("06-narrow", false, cx)?;
    narrow.tasks("07-failed", cx)?;
    narrow.confirm(cx);
    check([Ready, Ready, Ready, Ready, Partial], cx)?;
    narrow.tasks("08-partial", cx)?;
    narrow.confirm(cx);
    check([Ready; 5], cx)?;
    narrow.capture("09-complete", false, cx)?;
    fs.unpause_events_and_flush();
    narrow.close(cx)
}
