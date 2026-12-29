use super::*;
use anyhow::ensure;
use editor::Editor;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use project::{
    java_project::JavaSemanticState,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use theme::ActiveTheme as _;
use workspace::dock::PanelSizeState;

const ROOT: &str = "/north/store";
const SECOND_ROOT: &str = "/south/store";
const DEFERRED: &str = "/north/store/east/main/shop/checkout/billing/invoice/Invoice.java";
const MAIN: &str = "/north/store/east/main/shop/Quote.java";
const TEST: &str = "/north/store/east/test/shop/Quote.java";
const GENERATED: &str = "/north/store/east/apt/shop/QuoteMapper.java";
const WEST: &str = "/north/store/west/main/shop/Quote.java";
const NOTES: &str = "/north/store/notes.txt";
const METRICS: &str = "/south/store/src/lib.rs";
const OUTPUT: &str = "/north/store/east/apt";
const BINARY: &str = "/north/store/lib/ledger.jar";
const SOURCES: &str = "/north/store/lib/ledger-sources.jar";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("structure-dark") || output.ends_with("structure-light")
}

fn register_java(
    languages: &language::LanguageRegistry,
) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
    languages.add(Arc::new(Language::new(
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
    languages.register_fake_lsp("Java", FakeLspAdapter {
        name: "jdtls",
        capabilities: lsp::ServerCapabilities {
            text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(lsp::TextDocumentSyncKind::INCREMENTAL)),
            ..Default::default()
        },
        initializer: Some(Box::new(|server| {
            server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(|request, _| async move {
                Ok(Some(match request.command.as_str() {
                    "java.project.getAll" => json!(["file:///north/store/east", "file:///north/store/west"]),
                    "java.project.listSourcePaths" => json!({"status":true,"data":[
                        {"projectName":"core","path":"/north/store/east/main"},
                        {"projectName":"core","path":"/north/store/west/main"}
                    ]}),
                    "java.project.getSettings" => {
                        let directory = request.arguments.first().and_then(|value| value.as_str())
                            .and_then(|uri| uri.strip_prefix("file://")).context("Missing module URI")?;
                        let mut entries = vec![
                            json!({"kind":3,"path":format!("{directory}/main")}),
                            json!({"kind":3,"path":"/north/store/shared"}),
                        ];
                        if directory.ends_with("/east") {
                            entries.extend([
                                json!({"kind":3,"path":"/north/store/east/test","attributes":{"test":"true"}}),
                                json!({"kind":3,"path":"/north/store/east/apt","attributes":{"m2e-apt":"true"}}),
                                json!({"kind":1,"path":BINARY,"attributes":{"maven.scope":"compile"}}),
                            ]);
                        }
                        json!({
                            "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                            "org.eclipse.jdt.ls.core.classpathEntries":entries,
                        })
                    }
                    "java.project.resolveSourceAttachment" => json!({"attributes":{"jarPath":BINARY,"sourceAttachmentPath":SOURCES}}),
                    command => anyhow::bail!("Unexpected test import {command}"),
                }))
            });
        })),
        ..Default::default()
    })
}

struct Preview<'a> {
    output: &'a Path,
    handle: WindowHandle<MultiWorkspace>,
    panel: Entity<ProjectPanel>,
    project: Entity<Project>,
    panel_width: gpui::Pixels,
}

impl<'a> Preview<'a> {
    fn new(
        output: &'a Path,
        narrow: bool,
        app_state: Arc<AppState>,
        project: Entity<Project>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let (width, height, panel_width) = if narrow {
            (572., 532., 204.)
        } else {
            (1120., 760., 430.)
        };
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
            {
                let project = project.clone();
                move |window, cx| {
                    let workspace =
                        cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                }
            },
        )?;
        let (workspace, context) = handle.update(cx, |multi, window, cx| {
            (multi.workspace().downgrade(), window.to_async(cx))
        })?;
        let panel = cx
            .foreground_executor
            .block_test(ProjectPanel::load(workspace, context))?;
        handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.add_panel(panel.clone(), window, cx);
                workspace.set_panel_size_state::<ProjectPanel>(
                    PanelSizeState {
                        size: Some(px(panel_width)),
                        flex: None,
                    },
                    window,
                    cx,
                );
                workspace.open_panel::<ProjectPanel>(window, cx);
            })
        })?;
        Ok(Self {
            output,
            handle,
            panel,
            project,
            panel_width: px(panel_width),
        })
    }

    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(250));
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn open(&self, path: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = cx
            .read(|cx| self.project.read(cx).find_project_path(path, cx))
            .context("Fixture file")?;
        let task = self.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.open_path(target, None, true, window, cx)
            })
        })?;
        cx.foreground_executor.block_test(task)?;
        self.settle(cx)?;
        self.active(path, cx)
    }

    fn active(&self, path: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| {
            let workspace = multi.workspace().read(cx);
            let active = workspace
                .active_project_path(cx)
                .context("Expected active path")?;
            ensure!(
                self.project.read(cx).absolute_path(&active, cx).as_deref()
                    == Some(Path::new(path)),
                "Wrong destination {active:?}"
            );
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .context("Expected editor")?;
            ensure!(
                editor.focus_handle(cx).contains_focused(window, cx),
                "Editor did not receive focus"
            );
            println!("Opened {active:?}");
            anyhow::Ok(())
        })?
    }

    fn focus(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            window.focus(&self.panel.focus_handle(cx), cx)
        })?;
        self.settle(cx)
    }

    fn selected(&self, cx: &VisualTestAppContext) -> Option<PathBuf> {
        cx.read(|cx| {
            let path = self.panel.read(cx).selected_entry_project_path(cx)?;
            self.project.read(cx).absolute_path(&path, cx)
        })
    }

    fn check(
        &self,
        path: Option<&str>,
        structured: bool,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let selected = self.selected(cx);
        if selected.as_deref() != path.map(Path::new) {
            self.capture("unexpected-selection", cx)?;
        }
        ensure!(
            selected.as_deref() == path.map(Path::new),
            "Expected {path:?}, selected {selected:?}"
        );
        self.handle.update(cx, |_, window, cx| {
            let panel_focus = self.panel.focus_handle(cx);
            ensure!(
                panel_focus.is_focused(window),
                "Panel lost focus at {selected:?}. Expected {panel_focus:?}, got {:?} in {:?}",
                window.focused(cx),
                window.context_stack(),
            );
            ensure!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("ProjectPanel")
                        && context.contains("not_editing")
                        && context.contains("project_structure") == structured),
                "Unexpected panel context at {selected:?}: {:?}",
                window.context_stack()
            );
            anyhow::Ok(())
        })?
    }

    fn visible_selection(
        &self,
        screenshot: &image::RgbaImage,
        window: &gpui::Window,
        cx: &App,
    ) -> Option<Bounds<gpui::Pixels>> {
        let scale = window.scale_factor();
        let colors = cx.theme().colors();
        let panel_width = (f32::from(self.panel_width) * scale) as u32;
        window.painted_quads().into_iter().find_map(|quad| {
            // GPUI splits rounded rows into an interior and masked strips.
            // Verify the whole projected row on the composited texture, since
            // the selected path can still be hidden by a collapsed ancestor.
            let bounds = quad.bounds.map(|value| px(value.0 / scale));
            if bounds.top() < px(64.)
                || bounds.bottom() > window.viewport_size().height
                || bounds.left() >= px(80.)
                || bounds.size.width < self.panel_width * 0.8
                || !(px(20.)..=px(60.)).contains(&bounds.size.height)
            {
                return None;
            }
            let left = quad.bounds.left().0 as u32;
            let top = quad.bounds.top().0 as u32;
            let bottom = quad.bounds.bottom().0 as u32 - 1;
            let band = |y, color: gpui::Hsla| {
                let color = color.to_rgb();
                let rgba = [color.r, color.g, color.b, color.a]
                    .map(|channel| (channel * 255.).round() as u8);
                let matches = (left..left + panel_width)
                    .filter(|&x| {
                        screenshot
                            .get_pixel_checked(x, y)
                            .is_some_and(|pixel| pixel.0 == rgba)
                    })
                    .count();
                matches * 2 > panel_width as usize
            };
            let inset = (scale * 2.) as u32;
            let fill = quad.background == gpui::Background::from(colors.element_selected)
                && [top + inset, top.midpoint(bottom), bottom - inset]
                    .into_iter()
                    .all(|y| band(y, colors.element_selected));
            let outline = quad.border_color == colors.panel_focused_border
                && quad.border_widths.top.0 > 0.
                && band(top, colors.panel_focused_border)
                && band(bottom, colors.panel_focused_border);
            (fill || outline).then_some(bounds)
        })
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.settle(cx)?;
        let (viewport, focused) = self.handle.update(cx, |_, window, cx| -> Result<_> {
            ensure!(!window.is_window_active(), "Native preview became active");
            ensure!(
                self.panel.focus_handle(cx).is_rendered(window),
                "Project panel hidden"
            );
            Ok((
                window.viewport_size(),
                self.panel.focus_handle(cx).is_focused(window),
            ))
        })??;
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        let screenshot = cx.capture_screenshot(self.handle.into())?;
        screenshot.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        if focused {
            let visible = self
                .handle
                .update(cx, |_, window, cx| {
                    self.visible_selection(&screenshot, window, cx)
                })?
                .with_context(|| {
                    format!(
                        "No visible selected row in {name} for {:?}",
                        self.selected(cx)
                    )
                })?;
            println!("Selection {name} {visible:?}");
        }
        println!(
            "Captured {name} {viewport:?} selected={:?} panelFocus={focused} active=false",
            self.selected(cx)
        );
        Ok(())
    }

    fn press(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn popup(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            ensure!(!self.panel.focus_handle(cx).is_focused(window));
            ensure!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("menu"))
            );
            anyhow::Ok(())
        })?
    }

    fn rename_guard(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.open(NOTES, cx)?;
        self.focus(cx)?;
        self.check(Some(NOTES), false, cx)?;
        self.press("f2", cx)?;
        self.press("alt-right", cx)?;
        self.capture("17-edit-name", cx)?;
        ensure!(
            self.handle.update(cx, |_, window, _| {
                window.context_stack().iter().any(|context| {
                    context.contains("ProjectPanel")
                        && context.contains("editing")
                        && !context.contains("project_structure")
                })
            })?,
            "Switching views interrupted a filename edit"
        );
        self.press("escape", cx)?;
        self.capture("18-edit-cancelled", cx)?;
        self.check(Some(NOTES), false, cx)
    }

    fn choose_modules(&self, cancel_first: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        let trigger = point(px(63.), px(53.));
        if cancel_first {
            cx.simulate_click(self.handle.into(), trigger, Modifiers::none());
            self.settle(cx)?;
            self.press("home down", cx)?;
            self.capture("02-view-menu", cx)?;
            self.popup(cx)?;
            self.press("escape", cx)?;
            self.check(Some(MAIN), false, cx)?;
        }
        cx.simulate_click(self.handle.into(), trigger, Modifiers::none());
        self.settle(cx)?;
        self.press("home down enter", cx)
    }

    fn select(&self, path: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.handle.into(), "home");
        for _ in 0..32 {
            if self.selected(cx).as_deref() == Some(Path::new(path)) {
                self.settle(cx)?;
                return self.check(Some(path), true, cx);
            }
            cx.simulate_keystrokes(self.handle.into(), "down");
        }
        self.capture("unreachable-entry", cx)?;
        anyhow::bail!("Cannot reach {path} by keyboard")
    }

    fn protected(&self, path: Option<&str>, cx: &mut VisualTestAppContext) -> Result<()> {
        self.check(path, true, cx)?;
        self.press("f2", cx)?;
        self.check(path, true, cx)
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
    std::fs::create_dir_all(output)?;
    let theme = if output.ends_with("structure-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme":theme, "ui_language":"zh-CN", "load_direnv":"disabled",
        "code_quality":{"automatic":false}, "title_bar":{"show_sign_in":false},
        "project_panel":{"auto_reveal_entries":true,"auto_fold_dirs":false},
        "git":{"auto_fetch":{"enabled":false}},
        "read_only_files":["**/west/main/shop/*.java"],
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    cx.foreground_executor.block_test(fs.insert_tree(ROOT, json!({
        "east":{
            "main":{"shop":{"checkout":{"billing":{"invoice":{"Invoice.java":"package shop.checkout.billing.invoice; class Invoice {}"}}},"Quote.java":"package shop;\n\nclass Quote {\n    int total(int units) {\n        return units * 9;\n    }\n}\n"}},
            "test":{"shop":{"Quote.java":"package shop;\n\nclass Quote {\n    void testTotal() {\n        assert 18 == 2 * 9;\n    }\n}\n"}},
            "apt":{"shop":{"QuoteMapper.java":"package shop;\n\ninterface QuoteMapper {}\n"}}
        },
        "west":{"main":{"shop":{"Quote.java":"package shop;\n\nclass Quote {\n    int total(int units) {\n        return units * 12;\n    }\n}\n"}}},
        "shared":{"Shared.java":"class Shared {}\n"},
        "lib":{"ledger.jar":"", "ledger-sources.jar":""},
        "notes.txt":"Warehouse pricing\n"
    })));
    cx.foreground_executor.block_test(fs.insert_tree(
        SECOND_ROOT,
        json!({
            "Cargo.toml":"[package]\nname='metrics'\nversion='0.1.0'\n",
            "src":{"lib.rs":"pub struct Metrics;\n"}
        }),
    ));
    let inventory = || {
        let mut files = fs
            .paths(true)
            .into_iter()
            .filter(|path| path.starts_with(ROOT) || path.starts_with(SECOND_ROOT))
            .map(|path| (fs.write_count_for_path(&path), path))
            .collect::<Vec<_>>();
        files.sort_unstable();
        files
    };
    let before = inventory();
    ensure!(before.iter().any(|(_, path)| path == Path::new(MAIN)));
    let mut peers = register_java(&app_state.languages);
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        Ok(Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            project::LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        ))
    })?;
    let project = add_visual_worktree(project, Path::new(ROOT), cx)?;
    let project = add_visual_worktree(project, Path::new(SECOND_ROOT), cx)?;
    let tree = cx.update(|cx| -> Result<_> {
        let project = project.read(cx);
        let main = project
            .find_project_path(MAIN, cx)
            .context("Missing main")?;
        let other = project
            .find_project_path("/south/store/src/lib.rs", cx)
            .context("Missing second root")?;
        let store = project.worktree_store();
        ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 2);
        TrustedWorktrees::try_get_global(cx)
            .context("Missing trust store")?
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [main.worktree_id, other.worktree_id]
                        .map(PathTrust::Worktree)
                        .into_iter()
                        .collect(),
                    cx,
                );
            });
        Ok(main.worktree_id)
    })?;
    let wide = Preview::new(output, false, app_state.clone(), project.clone(), cx)?;
    wide.open(MAIN, cx)?;
    spring::wait_for(cx, 12, "mock Java import", |cx| {
        Ok(matches!(
            project.read(cx).java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        )
        .then_some(()))
    })?;
    let _peer = peers.try_recv().context("Missing JDT fixture")?;
    let resolve = project.update(cx, |project, cx| {
        project.resolve_java_class(
            tree,
            PathBuf::from("/north/store/east"),
            "jdt://contents/ledger.jar/shop/Rate.class".into(),
            cx,
        )
    });
    let library = cx.foreground_executor.block_test(resolve)?;
    ensure!(
        library.binary == Path::new(BINARY)
            && library.sources.as_deref() == Some(Path::new(SOURCES))
    );
    cx.read(|cx| -> Result<()> {
        let model = project
            .read(cx)
            .java_project(tree)
            .and_then(|state| state.snapshot())
            .context("Missing Java model")?;
        ensure!(
            model
                .modules()
                .filter(|module| module.name.as_deref() == Some("core"))
                .count()
                == 2
        );
        ensure!(
            model
                .source_ownership(Path::new("/north/store/shared/Shared.java"))
                .is_none()
        );
        for (path, test, generated) in [
            (MAIN, false, false),
            (TEST, true, false),
            (GENERATED, false, true),
            (WEST, false, false),
        ] {
            let (_, Some(source)) = model
                .source_ownership(Path::new(path))
                .context("Unowned source")?
            else {
                anyhow::bail!("Unknown source root for {path}");
            };
            ensure!(source.test == test && source.generated.is_some() == generated);
        }
        for (path, writable) in [(MAIN, true), (TEST, true), (WEST, false), (GENERATED, false), (OUTPUT, false)] {
            let target = project.read(cx).find_project_path(path, cx).context("Fixture entry")?;
            ensure!(project.read(cx).can_modify_entry(&target, cx) == writable, "Wrong write access for {path}");
        }
        println!("Two core modules, production/test sources, read-only west, generated apt, shared conflict and attached ledger sources verified");
        ensure!(cx.theme().name.as_ref() == theme);
        Ok(())
    })?;
    wide.focus(cx)?;
    wide.capture("01-project", cx)?;
    wide.check(Some(MAIN), false, cx)?;
    let main_editor = wide.handle.update(cx, |multi, window, cx| -> Result<_> {
        let editor = multi
            .workspace()
            .read(cx)
            .active_item_as::<Editor>(cx)
            .context("Production editor")?;
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                editor::SelectionEffects::default(),
                window,
                cx,
                |selections| {
                    selections
                        .select_ranges([language::Point::new(3, 8)..language::Point::new(3, 13)]);
                },
            );
        });
        Ok(editor)
    })??;
    wide.choose_modules(true, cx)?;
    wide.press("cmd-right", cx)?;
    wide.capture("03-modules", cx)?;
    wide.check(Some(MAIN), true, cx)?;
    wide.select(METRICS, cx)?;
    wide.capture("03a-second-root", cx)?;
    wide.select(OUTPUT, cx)?;
    wide.protected(Some(OUTPUT), cx)?;
    wide.capture("03b-generated-directory", cx)?;
    wide.select(GENERATED, cx)?;
    wide.protected(Some(GENERATED), cx)?;
    wide.capture("04-generated", cx)?;
    wide.select(TEST, cx)?;
    wide.press("down down", cx)?;
    wide.protected(None, cx)?;
    wide.press("shift-f10", cx)?;
    wide.capture("05-attached-library", cx)?;
    wide.popup(cx)?;
    wide.press("escape", cx)?;
    wide.check(None, true, cx)?;
    wide.select(WEST, cx)?;
    wide.protected(Some(WEST), cx)?;
    wide.press("down", cx)?;
    wide.protected(None, cx)?;
    wide.capture("06-conflict", cx)?;
    wide.select(MAIN, cx)?;
    let deferred_entry = |cx: &App| {
        let project = project.read(cx);
        project
            .find_project_path(DEFERRED, cx)
            .and_then(|path| project.entry_for_path(&path, cx).map(|entry| entry.id))
    };
    ensure!(
        cx.read(deferred_entry).is_none(),
        "Module view expanded a deferred package without a request"
    );
    wide.press("alt-right", cx)?;
    spring::wait_for(cx, 6, "deferred package source", |cx| {
        Ok(deferred_entry(cx))
    })?;
    wide.check(Some(MAIN), true, cx)?;
    wide.press("cmd-right", cx)?;
    wide.select(DEFERRED, cx)?;
    wide.select(MAIN, cx)?;
    wide.capture("07-packages", cx)?;
    wide.press("left left", cx)?;
    wide.protected(None, cx)?;
    wide.capture("08-package-folded", cx)?;
    wide.press("right right", cx)?;
    wide.check(Some(MAIN), true, cx)?;
    wide.press("down", cx)?;
    wide.check(Some(TEST), true, cx)?;
    wide.press("enter", cx)?;
    wide.active(TEST, cx)?;
    wide.capture("09-test-open", cx)?;
    wide.focus(cx)?;
    wide.check(Some(TEST), true, cx)?;
    wide.press("shift-f10", cx)?;
    wide.popup(cx)?;
    wide.press("home down", cx)?;
    wide.capture("10-reveal-menu", cx)?;
    wide.press("enter", cx)?;
    wide.check(Some(TEST), false, cx)?;
    wide.capture("11-test-project", cx)?;
    wide.press("alt-right", cx)?;
    wide.check(Some(TEST), true, cx)?;
    wide.select(WEST, cx)?;
    wide.press("alt-right", cx)?;
    wide.check(Some(WEST), true, cx)?;
    wide.open(MAIN, cx)?;
    wide.handle.update(cx, |multi, _, cx| -> Result<()> {
        ensure!(
            multi.workspace().read(cx).active_item_as::<Editor>(cx) == Some(main_editor.clone())
        );
        let editor = main_editor.read(cx);
        let selection = editor.selections.newest_anchor();
        let text = editor
            .buffer()
            .read(cx)
            .snapshot(cx)
            .text_for_range(selection.start..selection.end)
            .collect::<String>();
        ensure!(text == "total", "Original selection changed to {text:?}");
        println!("Reopened the original editor with the same selected text");
        Ok(())
    })??;
    wide.focus(cx)?;
    wide.check(Some(MAIN), true, cx)?;
    wide.capture("12-follow", cx)?;
    let narrow = Preview::new(output, true, app_state, project.clone(), cx)?;
    narrow.open(TEST, cx)?;
    narrow.focus(cx)?;
    narrow.check(Some(TEST), false, cx)?;
    narrow.capture("13-narrow-project", cx)?;
    narrow.choose_modules(false, cx)?;
    narrow.check(Some(TEST), true, cx)?;
    narrow.capture("14-narrow-modules", cx)?;
    narrow.press("alt-right", cx)?;
    narrow.check(Some(TEST), true, cx)?;
    narrow.capture("15-narrow-packages", cx)?;
    narrow.press("alt-left alt-left", cx)?;
    narrow.check(Some(TEST), false, cx)?;
    narrow.capture("16-return", cx)?;
    narrow.close(cx)?;
    wide.focus(cx)?;
    wide.press("alt-right", cx)?;
    wide.rename_guard(cx)?;
    wide.close(cx)?;
    ensure!(
        inventory() == before,
        "A view operation changed a project file"
    );
    println!("Both worktrees preserved their entries and write counts");
    Ok(())
}
