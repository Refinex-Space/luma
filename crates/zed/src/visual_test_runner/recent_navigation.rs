use super::*;
use anyhow::ensure;
use editor::Editor;
use language::{FakeLspAdapter, Point};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    ops::Range,
};
use theme::ActiveTheme as _;
use workspace::dock::{Panel as _, PanelCount};

const ROOT: &str = "/storefront";
const SOURCE: &str = "/storefront/src/checkout.rs";
const BILLING: &str = "/storefront/src/billing/quote.rs";
const SHIPPING: &str = "/storefront/src/shipping/quote.rs";
const CART: &str = "/storefront/src/cart.rs";
const OTHER: &str = "/storefront/tests/checkout.rs";
const UNVISITED: &str = "/storefront/src/receipts.rs";
const FEE: &str = "const HANDLING: u32 = 8;";
const LIMIT: &str = "const ITEM_LIMIT: usize = 24;";
const CURSOR: Site = Site(SOURCE, 3, 7, 7);
const DEFINITION: Site = Site(BILLING, 0, 7, 15);
const FIRST: Site = Site(SOURCE, 3, 4, 12);
const SECOND: Site = Site(SOURCE, 7, 16, 24);
const HISTORY: Site = Site(SOURCE, 7, 18, 18);
const SIBLING: Site = Site(OTHER, 3, 15, 23);
const RECEIPT: Site = Site(UNVISITED, 0, 7, 17);

#[derive(Clone, Copy, Debug)]
struct Site(&'static str, u32, u32, u32);

impl Site {
    fn range(self) -> Range<Point> {
        Point::new(self.1, self.2)..Point::new(self.1, self.3)
    }

    fn location(self) -> Result<lsp::Location> {
        Ok(lsp::Location {
            uri: lsp::Uri::from_file_path(self.0)
                .ok()
                .context("Fixture URI")?,
            range: lsp::Range::new(
                lsp::Position::new(self.1, self.2),
                lsp::Position::new(self.1, self.3),
            ),
        })
    }
}

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("recents-dark") || output.ends_with("recents-light")
}

fn serve(server: &mut lsp::FakeLanguageServer) {
    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
        let request = params.text_document_position_params;
        let cursor = CURSOR.location()?;
        ensure!(request.text_document.uri == cursor.uri && request.position == cursor.range.start);
        Ok(Some(lsp::GotoDefinitionResponse::Scalar(
            DEFINITION.location()?,
        )))
    });
    server.set_request_handler::<lsp::request::References, _, _>(|params, _| async move {
        let request = params.text_document_position;
        let cursor = CURSOR.location()?;
        ensure!(request.text_document.uri == cursor.uri && request.position == cursor.range.start);
        Ok(Some(vec![
            SIBLING.location()?,
            SECOND.location()?,
            FIRST.location()?,
            SECOND.location()?,
        ]))
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Editor,
    History,
    EmptyHistory,
    Definition,
    Usages,
    Problems(usize),
}

struct Replay {
    handle: WindowHandle<MultiWorkspace>,
    directory: PathBuf,
    editors: Rc<RefCell<Vec<gpui::WeakEntity<Editor>>>>,
    other_loads: Rc<Cell<usize>>,
    _subscriptions: [gpui::Subscription; 2],
}

impl Replay {
    fn new(
        app: Arc<AppState>,
        project: Entity<Project>,
        directory: PathBuf,
        width: f32,
        height: f32,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        std::fs::create_dir_all(&directory)?;
        let editors = Rc::new(RefCell::new(Vec::new()));
        let other_loads = Rc::new(Cell::new(0));
        let subscriptions = cx.update(|cx| {
            let editors = editors.clone();
            let other_loads = other_loads.clone();
            let observe_editors = cx.observe_new(move |_: &mut Editor, _, cx| {
                editors.borrow_mut().push(cx.weak_entity());
            });
            let observe_loads = project.update(cx, |project, cx| {
                cx.subscribe(project.buffer_store(), move |project, _, event, cx| {
                    if let project::buffer_store::BufferStoreEvent::BufferAdded(buffer) = event
                        && let Some(file) = buffer.read(cx).file()
                        && project
                            .absolute_path(&project::ProjectPath::from_file(file.as_ref(), cx), cx)
                            .as_deref()
                            == Some(Path::new(OTHER))
                    {
                        other_loads.set(other_loads.get() + 1);
                    }
                })
            });
            [observe_editors, observe_loads]
        });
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
        Ok(Self {
            handle,
            directory,
            editors,
            other_loads,
            _subscriptions: subscriptions,
        })
    }

    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(350));
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn open(&self, path: &'static str, cx: &mut VisualTestAppContext) -> Result<()> {
        let open = self.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                let source = workspace
                    .project()
                    .read(cx)
                    .find_project_path(path, cx)
                    .context("Fixture path")?;
                anyhow::Ok(workspace.open_path(source, None, true, window, cx))
            })
        })??;
        cx.foreground_executor.block_test(open)?;
        self.settle(cx)?;
        self.expect(Focus::Editor, Site(path, 0, 0, 0), cx)
    }

    fn place(&self, site: Site, record: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| {
            let editor = multi
                .workspace()
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("Active editor")?;
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_point_silently(site.range().start, window, cx);
                if record {
                    editor.create_nav_history_entry(cx);
                }
            });
            anyhow::Ok(())
        })??;
        self.settle(cx)?;
        self.expect(Focus::Editor, site, cx)
    }

    fn keys(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        println!("Keys {keys}");
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn type_text(&self, text: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_input(self.handle.into(), text);
        self.settle(cx)
    }

    fn expect(&self, focus: Focus, target: Site, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            ensure!(!window.is_window_active(), "Replay took foreground focus");
            let workspace = multi.workspace().read(cx);
            let path = workspace.active_project_path(cx).context("Active path")?;
            let project = workspace.project().clone();
            ensure!(
                project.read(cx).absolute_path(&path, cx).as_deref() == Some(Path::new(target.0)),
                "Unexpected path {path:?} for {target:?}"
            );
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .context("Active editor")?;
            let contexts = window.context_stack();
            let picker = contexts.iter().any(|context| context.contains("Picker"));
            let locations = workspace.active_modal::<lsp_locations::LspLocationsPicker>(cx);
            let focused = match focus {
                Focus::Editor => !picker && editor.focus_handle(cx).is_focused(window),
                Focus::History | Focus::EmptyHistory => {
                    picker
                        && locations.is_none()
                        && !contexts
                            .iter()
                            .any(|context| context.contains("FileFinder"))
                }
                Focus::Usages | Focus::Definition => {
                    picker
                        && locations.is_some_and(|modal| {
                            modal.focus_handle(cx).contains_focused(window, cx)
                        })
                }
                Focus::Problems(count) => {
                    let panel = workspace
                        .panel::<diagnostics::ProblemsPanel>(cx)
                        .context("Problems panel")?;
                    let status = panel.read(cx).button_status(cx);
                    ensure!(
                        status.count == Some(PanelCount::Issues(count)),
                        "Unexpected problem count {status:?}"
                    );
                    let receipt = project
                        .read(cx)
                        .find_project_path(UNVISITED, cx)
                        .context("Receipt file")?;
                    ensure!(
                        project.read(cx).get_open_buffer(&receipt, cx).is_none(),
                        "Problems opened a file before confirmation"
                    );
                    !picker
                        && contexts
                            .iter()
                            .any(|context| context.contains("ProblemsPanel"))
                        && panel.focus_handle(cx).is_focused(window)
                }
            };
            ensure!(focused, "Expected {focus:?}, contexts {contexts:?}");
            let selected = editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let selection = editor.selections.newest::<Point>(&snapshot);
                selection.start..selection.end
            });
            ensure!(
                selected == target.range(),
                "Selection {selected:?} differs from {target:?}"
            );
            if matches!(focus, Focus::History | Focus::EmptyHistory) {
                let color = gpui::Background::from(cx.theme().colors().ghost_element_selected);
                let viewport = window.viewport_size();
                let scale = window.scale_factor();
                let selected = window
                    .painted_quads()
                    .into_iter()
                    .filter(|quad| quad.background == color)
                    .map(|quad| quad.bounds.map(|value| px(value.0 / scale)))
                    .find(|bounds| {
                        bounds.size.width > viewport.width * 0.38 && bounds.size.height > px(16.)
                    });
                ensure!(
                    selected.is_some() == (focus == Focus::History),
                    "History selection {selected:?} for {focus:?}"
                );
                if let Some(bounds) = selected {
                    ensure!(
                        bounds.left() >= px(0.)
                            && bounds.right() <= viewport.width
                            && bounds.top() >= px(0.)
                            && bounds.bottom() <= viewport.height,
                        "Clipped history row {bounds:?}"
                    );
                }
            }
            let previews = self
                .editors
                .borrow()
                .iter()
                .filter_map(|weak| weak.upgrade())
                .filter(|editor| {
                    editor.read(cx).read_only(cx) && editor.focus_handle(cx).is_rendered(window)
                })
                .collect::<Vec<_>>();
            if focus == Focus::Definition {
                let [preview] = previews.as_slice() else {
                    anyhow::bail!("Expected one visible definition editor")
                };
                let definition_path = project
                    .read(cx)
                    .find_project_path(BILLING, cx)
                    .context("Definition path")?;
                let buffer = project
                    .read(cx)
                    .get_open_buffer(&definition_path, cx)
                    .context("Definition buffer")?;
                preview.update(cx, |preview, cx| {
                    ensure!(
                        preview.soft_wrap_mode(cx) == editor::SoftWrap::EditorWidth,
                        "The definition preview must wrap at its own edge"
                    );
                    let columns = preview.visible_column_count().context("Preview viewport")?;
                    ensure!(
                        columns >= 36.,
                        "Only {columns} columns visible in the definition pane"
                    );
                    let buffers = preview
                        .buffer()
                        .read(cx)
                        .all_buffers_iter()
                        .collect::<Vec<_>>();
                    ensure!(buffers == [buffer], "Wrong preview document");
                    let highlights = preview.all_text_background_highlights(window, cx);
                    let snapshot = preview.display_snapshot(cx);
                    ensure!(
                        highlights.into_iter().any(|(range, color)| {
                            color == cx.theme().colors().search_match_background
                                && (range.start.to_point(&snapshot)..range.end.to_point(&snapshot))
                                    == DEFINITION.range()
                        }),
                        "Definition not highlighted"
                    );
                    anyhow::Ok(())
                })?;
            } else {
                ensure!(
                    previews.is_empty(),
                    "Unexpected preview after quick definition"
                );
            }
            println!("Verified {focus:?} {target:?} active=false");
            Ok(())
        })?
    }

    fn frame(
        &self,
        name: &str,
        focus: Focus,
        target: Site,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.expect(focus, target, cx)
            .with_context(|| format!("Frame {name}"))?;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.directory.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn run(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        for (path, code, note) in [
            (CART, LIMIT, " // per cart"),
            (SHIPPING, FEE, " // per parcel"),
        ] {
            self.open(path, cx)?;
            let column = code.len() as u32;
            self.place(Site(path, 0, column, column), false, cx)?;
            self.type_text(note, cx)?;
            let end = column + note.len() as u32;
            self.expect(Focus::Editor, Site(path, 0, end, end), cx)?;
        }
        self.open(BILLING, cx)?;
        self.place(Site(BILLING, 1, 8, 8), true, cx)?;
        self.open(SOURCE, cx)?;
        self.place(Site(SOURCE, 12, 4, 4), true, cx)?;
        self.place(HISTORY, true, cx)?;
        self.place(CURSOR, false, cx)?;
        self.keys("cmd-e", cx)?;
        self.frame("01-files", Focus::History, CURSOR, cx)?;
        self.type_text("quote.rs", cx)?;
        self.frame("02-same-name", Focus::History, CURSOR, cx)?;
        self.keys("escape", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-e", cx)?;
        self.type_text("receipts", cx)?;
        self.keys("enter", cx)?;
        self.frame("03-unvisited", Focus::EmptyHistory, CURSOR, cx)?;
        self.keys("escape", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-e", cx)?;
        self.keys("cmd-e", cx)?;
        self.frame("04-edited-files", Focus::History, CURSOR, cx)?;
        self.type_text("checkout", cx)?;
        self.expect(Focus::EmptyHistory, CURSOR, cx)?;
        self.keys("escape", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-shift-e", cx)?;
        self.frame("05-locations", Focus::History, CURSOR, cx)?;
        self.keys("cmd-shift-e", cx)?;
        self.frame("06-edited-locations", Focus::History, CURSOR, cx)?;
        self.keys("cmd-shift-e", cx)?;
        self.type_text("let items", cx)?;
        self.frame("07-location-filter", Focus::History, CURSOR, cx)?;
        self.keys("enter", cx)?;
        self.expect(Focus::Editor, HISTORY, cx)?;
        self.keys("cmd-alt-left", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-alt-right", cx)?;
        self.expect(Focus::Editor, HISTORY, cx)?;
        self.keys("cmd-alt-left", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;

        self.keys("cmd-y", cx)?;
        self.frame("08-quick-definition", Focus::Definition, CURSOR, cx)?;
        self.keys("escape", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-y", cx)?;
        self.keys("enter", cx)?;
        self.expect(Focus::Editor, DEFINITION, cx)?;
        self.keys("cmd-alt-left", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-f7", cx)?;
        self.keys("cmd-k f", cx)?;
        self.keys("down", cx)?;
        self.frame("09-file-usages", Focus::Usages, CURSOR, cx)?;
        ensure!(
            self.other_loads.get() == 0,
            "File query loaded the sibling document"
        );
        self.keys("enter", cx)?;
        self.expect(Focus::Editor, SECOND, cx)?;
        self.keys("cmd-alt-left", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-alt-f7", cx)?;
        self.frame("10-project-usages", Focus::Usages, CURSOR, cx)?;
        ensure!(
            self.other_loads.get() == 1,
            "Project query did not load the sibling document"
        );
        self.keys("escape", cx)?;
        self.frame("11-restored", Focus::Editor, CURSOR, cx)
    }

    fn problems(
        &self,
        server: &lsp::FakeLanguageServer,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let error = lsp::DiagnosticSeverity::ERROR;
        let warning = lsp::DiagnosticSeverity::WARNING;
        for (file, findings) in [
            (
                SOURCE,
                vec![
                    (FIRST, warning, "Handle an empty list before estimating"),
                    (
                        SECOND,
                        error,
                        "Check for overflow before charging the order",
                    ),
                ],
            ),
            (
                OTHER,
                vec![(SIBLING, warning, "Include a test for zero-priced items")],
            ),
            (
                UNVISITED,
                vec![(RECEIPT, warning, "Use a unique receipt identifier")],
            ),
        ] {
            let diagnostics = findings
                .into_iter()
                .map(|(site, severity, message)| {
                    anyhow::Ok(lsp::Diagnostic {
                        range: site.location()?.range,
                        severity: Some(severity),
                        message: lsp::DiagnosticMessage::from(message),
                        ..Default::default()
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
                uri: lsp::Uri::from_file_path(file).ok().context("Problem URI")?,
                version: None,
                diagnostics,
            });
        }
        self.settle(cx)?;
        self.keys("cmd-6", cx)?;
        self.frame("12-current-problems", Focus::Problems(2), CURSOR, cx)?;
        self.keys("right", cx)?;
        self.keys("end up", cx)?;
        self.frame("13-project-problems", Focus::Problems(4), CURSOR, cx)?;
        self.keys("enter", cx)?;
        self.expect(Focus::Editor, RECEIPT, cx)?;
        self.keys("cmd-alt-left", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)?;
        self.keys("cmd-6", cx)?;
        self.keys("left escape", cx)?;
        self.expect(Focus::Editor, CURSOR, cx)
    }
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(
        app.fs.is_fake(),
        "Recent navigation requires the isolated workbench"
    );
    let theme = if output.ends_with("recents-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    ensure!(
        output.parent().is_some_and(|path| path.ends_with(locale)),
        "Unexpected locale {locale}"
    );
    let settings = json!({
        "theme":theme, "ui_language":locale, "autosave":"off", "load_direnv":"disabled",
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
        trusted_worktrees::init(Default::default(), cx);
        for asset in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)?;
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    let fs = app.fs.as_fake();
    cx.foreground_executor.block_test(fs.insert_tree(ROOT, json!({
        "src": {
            "billing": {
                "quote.rs": concat!(
                    "pub fn subtotal(prices: &[u32]) -> u32 {\n",
                    "    prices.iter().copied().sum()\n}\n\n",
                    "pub fn discounted(prices: &[u32], credit: u32) -> u32 {\n",
                    "    subtotal(prices).saturating_sub(credit)\n}\n"
                )
            },
            "shipping": {
                "quote.rs": format!("{FEE}\n\npub fn delivery(parcels: u32) -> u32 {{\n    HANDLING * parcels\n}}\n")
            },
            "cart.rs": format!("{LIMIT}\n\npub fn can_add(items: usize) -> bool {{\n    items < ITEM_LIMIT\n}}\n"),
            "checkout.rs": concat!(
                "use crate::billing::quote::subtotal;\n\n",
                "pub fn estimate(prices: &[u32]) -> u32 {\n",
                "    subtotal(prices)\n}\n\n",
                "pub fn checkout(prices: &[u32]) -> u32 {\n",
                "    let items = subtotal(prices);\n",
                "    let delivery = delivery_cost(items);\n",
                "    items + delivery\n}\n\n",
                "fn delivery_cost(items: u32) -> u32 {\n",
                "    if items >= 100 { 0 } else { 8 }\n}\n"
            ),
            "receipts.rs": "pub fn receipt_id(order: u32) -> String { order.to_string() }\n"
        },
        "tests": {
            "checkout.rs": "use storefront::billing::quote::subtotal;\n#[test]\nfn total() {\n    assert_eq!(subtotal(&[4, 8]), 12);\n}\n"
        }
    })));
    let files = [CART, SHIPPING, BILLING, SOURCE, OTHER, UNVISITED];
    let writes = files.map(|file| fs.write_count_for_path(file));
    app.languages.add(language::rust_lang());
    let mut servers = app.languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "storefront-rust",
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                definition_provider: Some(lsp::OneOf::Left(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new(serve)),
            ..Default::default()
        },
    );
    for (view, width, height) in [("wide", 1040., 704.), ("narrow", 480., 632.)] {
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
            let owner = project.read(cx);
            let source = owner
                .find_project_path(SOURCE, cx)
                .context("Fixture source")?;
            let store = owner.worktree_store();
            ensure!(owner.fs().is_fake() && owner.visible_worktrees(cx).count() == 1);
            TrustedWorktrees::try_get_global(cx)
                .context("Test trust store")?
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(source.worktree_id)]
                            .into_iter()
                            .collect(),
                        cx,
                    );
                });
            Ok(())
        })?;
        let store = cx.read(|cx| project.read(cx).lsp_store());
        let replay = Replay::new(app.clone(), project, output.join(view), width, height, cx)?;
        let result = replay.run(cx);
        let server = servers
            .try_recv()
            .context("Expected the in-memory Rust server")?;
        let result = result.and_then(|()| replay.problems(&server, cx));
        let mut shutdown =
            server.set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| async { Ok(()) });
        let endpoint = Arc::downgrade(&server.server);
        let mut exits = server.handle_notification::<lsp::notification::Exit, _>(move |_, _| {
            if let Some(endpoint) = endpoint.upgrade() {
                // The fake peer uses the same transport as the client. On exit
                // release its I/O instead of running a second client shutdown.
                drop(endpoint.shutdown());
            }
        });
        let stop = store.update(cx, |store, cx| store.shutdown_all_language_servers(cx));
        cx.foreground_executor.block_test(stop);
        cx.run_until_parked();
        replay
            .handle
            .update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        result.with_context(|| format!("Recent navigation {locale}/{theme}/{view}"))?;
        shutdown
            .try_recv()
            .context("No shutdown request at the in-memory server")?;
        exits
            .try_recv()
            .context("No exit notification at the in-memory server")?;
        ensure!(
            !server.server.is_connected(),
            "Fake transport is still connected"
        );
        ensure!(
            cx.read(|cx| store
                .read(cx)
                .language_server_for_id(server.server.server_id())
                .is_none()),
            "The language server is still registered"
        );
        println!("Verified in-memory language server shutdown and exit");
        ensure!(
            files.map(|file| fs.write_count_for_path(file)) == writes,
            "Fixture changed on disk"
        );
    }
    Ok(())
}
