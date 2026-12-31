use super::*;
use anyhow::ensure;
use editor::{Editor, OpenResultsIn, SelectionEffects};
use language::{FakeLspAdapter, Point};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use search::find_panel::FindPanel;
use serde_json::json;
use std::{cell::RefCell, ops::Range};
use theme::ActiveTheme as _;
use workspace::dock::PanelSizeState;

const ROOT: &str = "/billing";
const SOURCE: &str = "/billing/src/rates.rs";
const CALLER: &str = "/billing/src/invoice.rs";
const MONTHLY: &str = "/billing/src/monthly.rs";
const CURSOR: Target = Target::new(SOURCE, 0, 9, 9);
const DECLARATION: Target = Target::new(SOURCE, 0, 7, 12);
const CHECKOUT: Target = Target::new(CALLER, 2, 7, 15);
const FIRST: Target = Target::new(CALLER, 3, 4, 9);
const SECOND: Target = Target::new(CALLER, 3, 14, 19);
const THIRD: Target = Target::new(CALLER, 3, 24, 29);
const INDIRECT: Target = Target::new(MONTHLY, 3, 4, 9);
const VARIABLE: Target = Target::new(SOURCE, 7, 16, 16);
const LITERAL: Target = Target::new(SOURCE, 5, 14, 16);

#[derive(Clone, Copy, Debug)]
struct Target {
    path: &'static str,
    row: u32,
    start: u32,
    end: u32,
}

impl Target {
    const fn new(path: &'static str, row: u32, start: u32, end: u32) -> Self {
        Self {
            path,
            row,
            start,
            end,
        }
    }

    fn range(self) -> Range<Point> {
        Point::new(self.row, self.start)..Point::new(self.row, self.end)
    }

    fn span(self) -> lsp::Range {
        lsp::Range::new(
            lsp::Position::new(self.row, self.start),
            lsp::Position::new(self.row, self.end),
        )
    }

    fn location(self) -> Result<lsp::Location> {
        Ok(lsp::Location {
            uri: lsp::Uri::from_file_path(self.path)
                .map_err(|()| anyhow::anyhow!("Invalid fixture URI for {}", self.path))?,
            range: self.span(),
        })
    }

    fn function(self, name: &str, end_line: u32) -> Result<lsp::CallHierarchyItem> {
        Ok(lsp::CallHierarchyItem {
            name: name.to_owned(),
            kind: lsp::SymbolKind::FUNCTION,
            tags: None,
            detail: Some(format!("fn {name}")),
            uri: self.location()?.uri,
            range: lsp::Range::new(
                lsp::Position::new(self.row, 0),
                lsp::Position::new(end_line, 1),
            ),
            selection_range: self.span(),
            data: Some(json!(name)),
        })
    }
}

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("navigation-dark") || output.ends_with("navigation-light")
}

fn serve(server: &lsp::FakeLanguageServer) {
    server.set_request_handler::<lsp::request::References, _, _>(|request, _| async move {
        let source = request.text_document_position;
        ensure!(
            source.text_document.uri == CURSOR.location()?.uri
                && source.position == CURSOR.span().start
        );
        println!("References requested for rates::quote");
        Ok(Some(
            [THIRD, INDIRECT, DECLARATION, SECOND, FIRST, SECOND]
                .into_iter()
                .map(Target::location)
                .collect::<Result<_>>()?,
        ))
    });
    server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(
        |request, _| async move {
            ensure!(
                request.text_document_position_params.text_document.uri == CURSOR.location()?.uri
            );
            Ok(Some(vec![DECLARATION.function("quote", 2)?]))
        },
    );
    server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(
        |request, _| async move {
            if request.item.data == Some(json!("checkout")) {
                return Ok(Some(Vec::new()));
            }
            ensure!(request.item.data == Some(json!("quote")));
            let from = CHECKOUT.function("checkout", 4)?;
            // One caller can be split over multiple records, with duplicate ranges and no ordering.
            Ok(Some(vec![
                lsp::CallHierarchyIncomingCall {
                    from: from.clone(),
                    from_ranges: vec![THIRD.span(), FIRST.span()],
                },
                lsp::CallHierarchyIncomingCall {
                    from,
                    from_ranges: vec![SECOND.span(), FIRST.span()],
                },
            ]))
        },
    );
    server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
        |request, _| async move {
            ensure!(request.item.data == Some(json!("checkout")));
            Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                to: DECLARATION.function("quote", 2)?,
                from_ranges: vec![THIRD.span(), FIRST.span(), SECOND.span()],
            }]))
        },
    );
}

#[derive(Clone, Copy, Debug)]
enum Focus {
    Editor,
    References,
    Calls,
    ValueSources,
    Find,
}

struct Preview<'a> {
    output: &'a Path,
    handle: WindowHandle<MultiWorkspace>,
    panel: Entity<FindPanel>,
    editors: Rc<RefCell<Vec<gpui::WeakEntity<Editor>>>>,
    _observer: gpui::Subscription,
}

impl<'a> Preview<'a> {
    fn new(
        output: &'a Path,
        narrow: bool,
        project: Entity<Project>,
        app_state: Arc<AppState>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let (width, height) = if narrow { (520., 660.) } else { (1160., 810.) };
        let editors = Rc::new(RefCell::new(Vec::new()));
        let observer = cx.update({
            let editors = editors.clone();
            |cx| {
                cx.observe_new(move |_: &mut Editor, _, cx| {
                    editors.borrow_mut().push(cx.weak_entity());
                })
            }
        });
        let source = cx
            .read(|cx| project.read(cx).find_project_path(SOURCE, cx))
            .context("Source path")?;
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
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            },
        )?;
        let (panel, open) = handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                search::find_panel::add_to_workspace(workspace, window, cx);
                workspace.set_panel_size_state::<FindPanel>(
                    PanelSizeState {
                        size: Some(px(320.)),
                        flex: None,
                    },
                    window,
                    cx,
                );
                (
                    workspace.panel::<FindPanel>(cx),
                    workspace.open_path(source, None, true, window, cx),
                )
            })
        })?;
        cx.foreground_executor.block_test(open)?;
        let this = Self {
            output,
            handle,
            panel: panel.context("Missing Find panel")?,
            editors,
            _observer: observer,
        };
        this.settle(cx)?;
        this.place_cursor(CURSOR, cx)?;
        Ok(this)
    }

    fn place_cursor(&self, target: Target, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            let editor = multi
                .workspace()
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("Source editor")?;
            editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::default().nav_history(false),
                    window,
                    cx,
                    |selections| selections.select_ranges([target.range()]),
                );
            });
            Ok(())
        })??;
        self.settle(cx)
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

    fn press(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        println!("Keys {keys}");
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn click(
        &self,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        println!("Click {position:?}");
        cx.simulate_click(self.handle.into(), position, Modifiers::none());
        self.settle(cx)
    }

    fn selection(
        &self,
        focus: Focus,
        expected: Target,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            let workspace = multi.workspace().read(cx);
            let project = workspace.project().read(cx);
            let path = workspace
                .active_project_path(cx)
                .context("No active path")?;
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .context("No active editor")?;
            let focused = match focus {
                Focus::Editor => editor.focus_handle(cx).is_focused(window),
                Focus::References => workspace
                    .active_modal::<lsp_locations::LspLocationsPicker>(cx)
                    .is_some_and(|picker| picker.focus_handle(cx).contains_focused(window, cx)),
                Focus::Calls => workspace
                    .active_modal::<call_hierarchy::CallHierarchyView>(cx)
                    .is_some_and(|picker| picker.focus_handle(cx).contains_focused(window, cx)),
                Focus::ValueSources => window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("Picker")),
                Focus::Find => self.panel.focus_handle(cx).is_focused(window),
            };
            ensure!(
                focused,
                "Expected {focus:?} at {path:?}, got {:?}",
                window.context_stack()
            );
            ensure!(
                project.absolute_path(&path, cx).as_deref() == Some(Path::new(expected.path)),
                "Wrong file {path:?} for {expected:?}"
            );
            let selected = editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let selection = editor.selections.newest::<Point>(&snapshot);
                selection.start..selection.end
            });
            ensure!(
                selected == expected.range(),
                "Wrong selection {selected:?} for {expected:?}"
            );
            println!("Selection {focus:?} {path:?} {selected:?}");
            Ok(())
        })?
    }

    fn check_preview(&self, target: Option<Target>, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            // Observe the editor actually painted by the picker or Find tab. Reading the
            // provider's desired match would also pass if the visible preview stayed stale.
            let editors = self
                .editors
                .borrow()
                .iter()
                .filter_map(|editor| editor.upgrade())
                .filter(|editor| {
                    editor.read(cx).read_only(cx) && editor.focus_handle(cx).is_rendered(window)
                })
                .collect::<Vec<_>>();
            let mut previews = Vec::new();
            for editor in editors {
                editor.update(cx, |editor, cx| {
                    let buffers = editor
                        .buffer()
                        .read(cx)
                        .all_buffers_iter()
                        .collect::<Vec<_>>();
                    let highlights = editor.all_text_background_highlights(window, cx);
                    let snapshot = editor.display_snapshot(cx);
                    for (range, color) in highlights {
                        if color == cx.theme().colors().search_match_background {
                            previews.push((
                                buffers.clone(),
                                range.start.to_point(&snapshot)..range.end.to_point(&snapshot),
                            ));
                        }
                    }
                });
            }
            let Some(target) = target else {
                ensure!(previews.is_empty(), "Stale preview {previews:?}");
                return Ok(());
            };
            let project = multi.workspace().read(cx).project().read(cx);
            let path = project
                .find_project_path(target.path, cx)
                .context("Preview target path")?;
            let buffer = project
                .get_open_buffer(&path, cx)
                .context("Preview target buffer")?;
            ensure!(
                previews == [(vec![buffer], target.range())],
                "Expected preview {target:?}, got {previews:?}"
            );
            println!("Preview {target:?}");
            Ok(())
        })?
    }

    fn frame(
        &self,
        name: &str,
        focus: Focus,
        active: Target,
        preview: Option<Target>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.settle(cx)?;
        self.handle.update(cx, |_, window, _| -> Result<()> {
            ensure!(!window.is_window_active(), "Preview took foreground focus");
            println!("Capture {name} {:?} active=false", window.viewport_size());
            Ok(())
        })??;
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        self.selection(focus, active, cx)?;
        self.check_preview(preview, cx)
    }

    fn find_hit(
        &self,
        next_row: bool,
        cx: &mut VisualTestAppContext,
    ) -> Result<gpui::Point<gpui::Pixels>> {
        // A native window has no TestWindow debug selectors. Match the real selected
        // tab and tree row, then click the adjacent match or the original tab.
        let image = cx.capture_screenshot(self.handle.into())?;
        self.handle.update(cx, |_, window, cx| {
            let scale = window.scale_factor();
            let viewport = window.viewport_size();
            let color = cx.theme().colors().element_selected;
            let rgb = color.to_rgb();
            let rgba = [rgb.r, rgb.g, rgb.b, rgb.a].map(|channel| (channel * 255.).round() as u8);
            window
                .painted_quads()
                .into_iter()
                .find_map(|quad| {
                    let bounds = quad.bounds.map(|value| px(value.0 / scale));
                    if quad.background != gpui::Background::from(color)
                        || bounds.top() < viewport.height * 0.4
                        || (next_row && bounds.left() > px(160.))
                        || bounds.size.width < px(56.)
                        || !(px(18.)..=px(32.)).contains(&bounds.size.height)
                        || (bounds.size.width > viewport.width * 0.38) != next_row
                    {
                        return None;
                    }
                    let y = quad.bounds.top().0 as u32 + (scale * 2.) as u32;
                    let left = quad.bounds.left().0 as u32;
                    let right = quad.bounds.right().0 as u32;
                    let pixels = (left..right)
                        .filter(|&x| {
                            image
                                .get_pixel_checked(x, y)
                                .is_some_and(|pixel| pixel.0 == rgba)
                        })
                        .count();
                    if pixels * 2 <= (right - left) as usize {
                        return None;
                    }
                    println!("Find selection {bounds:?}");
                    let offset = if next_row { 1.5 } else { 0.5 };
                    Some(point(
                        bounds.left() + px(40.),
                        bounds.top() + bounds.size.height * offset,
                    ))
                })
                .context("Find selection not visible")
        })?
    }

    fn wide(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.frame("01-source", Focus::Editor, CURSOR, None, cx)?;
        self.press("alt-shift-f12", cx)?;
        self.press("cmd-alt-right", cx)?;
        self.frame("02-references", Focus::References, CURSOR, Some(FIRST), cx)?;
        self.press("cmd-k f cmd-k f", cx)?;
        self.frame(
            "03-current-file",
            Focus::References,
            CURSOR,
            Some(DECLARATION),
            cx,
        )?;
        self.press("cmd-k f", cx)?;
        self.press("down", cx)?;
        self.frame(
            "04-reference-site",
            Focus::References,
            CURSOR,
            Some(SECOND),
            cx,
        )?;
        self.press("enter", cx)?;
        self.frame("05-jump", Focus::Editor, SECOND, None, cx)?;
        self.press("ctrl--", cx)?;
        self.frame("06-back", Focus::Editor, CURSOR, None, cx)?;
        self.press("alt-shift-f12", cx)?;
        self.press("cmd-k enter", cx)?;
        self.frame("07-find-references", Focus::Find, CURSOR, Some(FIRST), cx)?;
        let first_tab = self.find_hit(false, cx)?;
        self.click(self.find_hit(true, cx)?, cx)?;
        self.frame("08-click", Focus::Find, CURSOR, Some(SECOND), cx)?;
        self.press("down down down", cx)?;
        self.frame("09-other-file", Focus::Find, CURSOR, Some(INDIRECT), cx)?;
        self.press("escape", cx)?;
        self.selection(Focus::Editor, CURSOR, cx)?;

        self.press("cmd-k cmd-h", cx)?;
        self.press("cmd-alt-right", cx)?;
        self.frame("10-caller", Focus::Calls, CURSOR, Some(FIRST), cx)?;
        self.press("cmd-k f cmd-k f", cx)?;
        self.frame("11-no-local-caller", Focus::Calls, CURSOR, None, cx)?;
        self.press("cmd-k enter", cx)?;
        self.selection(Focus::Calls, CURSOR, cx)?;
        self.press("cmd-k f", cx)?;
        self.press("cmd-k g", cx)?;
        self.press("down", cx)?;
        self.frame("12-individual", Focus::Calls, CURSOR, Some(SECOND), cx)?;
        self.press("cmd-k right", cx)?;
        self.press("cmd-k cmd-h", cx)?;
        self.press("cmd-k g", cx)?;
        self.frame("13-callee", Focus::Calls, CURSOR, Some(DECLARATION), cx)?;
        self.press("cmd-k left", cx)?;
        self.frame("14-parent", Focus::Calls, CURSOR, Some(SECOND), cx)?;
        self.press("down", cx)?;
        self.frame("15-third", Focus::Calls, CURSOR, Some(THIRD), cx)?;
        self.press("cmd-k enter", cx)?;
        self.frame("16-find-calls", Focus::Find, CURSOR, Some(FIRST), cx)?;
        self.press("down down down", cx)?;
        self.frame("17-last-site", Focus::Find, CURSOR, Some(THIRD), cx)?;
        self.click(first_tab, cx)?;
        self.frame(
            "18-revisit-references",
            Focus::Find,
            CURSOR,
            Some(INDIRECT),
            cx,
        )?;
        self.press("enter", cx)?;
        self.frame(
            "19-open-pinned",
            Focus::Editor,
            INDIRECT,
            Some(INDIRECT),
            cx,
        )?;
        self.press("ctrl--", cx)?;
        self.frame("20-back-pinned", Focus::Editor, CURSOR, Some(INDIRECT), cx)?;
        self.click(first_tab, cx)?;
        self.press("escape", cx)?;
        self.press("cmd-k cmd-h", cx)?;
        self.press("cmd-k g", cx)?;
        self.press("down", cx)?;
        self.press("cmd-enter", cx)?;
        self.frame("20a-split", Focus::Editor, SECOND, None, cx)?;
        self.panes(2, cx)?;
        self.press("ctrl--", cx)?;
        self.frame("20b-split-return", Focus::Editor, CURSOR, None, cx)?;
        self.trace_value(cx)
    }

    fn trace_value(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.place_cursor(VARIABLE, cx)?;
        cx.dispatch_action(self.handle.into(), editor::actions::ShowValueSources);
        self.settle(cx)?;
        self.press("cmd-alt-right", cx)?;
        cx.simulate_input(self.handle.into(), ui::t("Expression"));
        self.frame(
            "20c-filtered-source",
            Focus::ValueSources,
            VARIABLE,
            Some(LITERAL),
            cx,
        )?;
        cx.dispatch_action(self.handle.into(), lsp_locations::PinNavigationResults);
        self.frame(
            "20d-source-pinned",
            Focus::Find,
            VARIABLE,
            Some(LITERAL),
            cx,
        )?;
        self.press("down", cx)?;
        self.check_preview(Some(LITERAL), cx)?;
        self.press("enter", cx)?;
        self.frame("20e-source-open", Focus::Editor, LITERAL, Some(LITERAL), cx)?;
        self.press("ctrl--", cx)?;
        self.frame(
            "20f-source-return",
            Focus::Editor,
            VARIABLE,
            Some(LITERAL),
            cx,
        )?;
        self.click(self.find_hit(false, cx)?, cx)?;
        self.edit(LITERAL, "98", cx)?;
        self.press("enter alt-enter", cx)?;
        self.frame("20g-source-expired", Focus::Find, VARIABLE, None, cx)?;
        self.panes(2, cx)?;
        println!("Filtered value source pinned, opened and retired after the edit");
        Ok(())
    }

    fn narrow(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.press("cmd-k cmd-h", cx)?;
        self.press("cmd-alt-down", cx)?;
        self.press("cmd-k g", cx)?;
        self.press("down down", cx)?;
        self.frame("21-narrow-calls", Focus::Calls, CURSOR, Some(THIRD), cx)?;
        self.press("enter", cx)?;
        self.frame("22-call-jump", Focus::Editor, THIRD, None, cx)?;
        self.press("ctrl--", cx)?;
        self.selection(Focus::Editor, CURSOR, cx)?;
        self.press("alt-shift-f12", cx)?;
        self.press("cmd-alt-down", cx)?;
        self.frame(
            "23-narrow-references",
            Focus::References,
            CURSOR,
            Some(FIRST),
            cx,
        )?;
        self.press("down down down down", cx)?;
        self.frame(
            "23a-narrow-last",
            Focus::References,
            CURSOR,
            Some(DECLARATION),
            cx,
        )?;
        self.press("cmd-k enter", cx)?;
        self.frame("24-narrow-find", Focus::Find, CURSOR, Some(FIRST), cx)?;
        self.press("down", cx)?;
        self.frame("25-narrow-second", Focus::Find, CURSOR, Some(SECOND), cx)?;
        self.edit(SECOND, "updated", cx)?;
        self.frame("26-expired", Focus::Find, CURSOR, None, cx)?;
        self.press("enter alt-enter", cx)?;
        self.frame("27-rejected", Focus::Find, CURSOR, None, cx)?;
        self.panes(1, cx)?;
        println!("Expired tab refused opening and splitting");
        Ok(())
    }

    fn edit(&self, site: Target, replacement: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, _, cx| -> Result<()> {
            let project = multi.workspace().read(cx).project().read(cx);
            let target = project.find_project_path(site.path, cx).context("Target")?;
            let buffer = project
                .get_open_buffer(&target, cx)
                .context("Open buffer")?;
            buffer
                .update(cx, |buffer, cx| {
                    buffer.edit([(site.range(), replacement)], None, cx)
                })
                .context("Unsaved edit was not applied")?;
            Ok(())
        })??;
        self.settle(cx)
    }

    fn panes(&self, count: usize, cx: &mut VisualTestAppContext) -> Result<()> {
        ensure!(
            self.handle
                .update(cx, |multi, _, cx| multi.workspace().read(cx).panes().len())?
                == count
        );
        println!("Verified {count} editor panes");
        Ok(())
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
    let theme = if output.ends_with("navigation-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme":theme, "ui_language":"zh-CN", "load_direnv":"disabled",
        "lsp_results_location":"picker", "code_quality":{"automatic":false},
        "title_bar":{"show_sign_in":false}, "git":{"auto_fetch":{"enabled":false}},
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    cx.foreground_executor.block_test(fs.insert_tree(ROOT, json!({
        "src":{
            "rates.rs":concat!(
                "pub fn quote(units: u32) -> u32 {\n    units * 12\n}\n\n",
                "pub fn total() -> u32 {\n    let net = 96;\n    let gross = net;\n",
                "    let due = gross;\n    due\n}\n",
            ),
            "invoice.rs":"use crate::rates::quote;\n\npub fn checkout() {\n    quote(1); quote(2); quote(3);\n}\n",
            "monthly.rs":"use crate::rates::quote;\n\npub fn monthly_rate() -> fn(u32) -> u32 {\n    quote\n}\n",
            "lib.rs":"pub mod rates;\npub mod invoice;\npub mod monthly;\n"
        }
    })));
    let paths = [SOURCE, CALLER, MONTHLY];
    let writes = paths.map(|path| fs.write_count_for_path(Path::new(path)));
    app_state.languages.add(language::rust_lang());
    let mut servers = app_state.languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "invoice-rust",
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                references_provider: Some(lsp::OneOf::Left(true)),
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        call_hierarchy::init(cx);
        ensure!(editor::semantic_results::available(cx));
        ensure!(
            editor::EditorSettings::get_global(cx).lsp_results_location == OpenResultsIn::Picker
        );
        for path in [
            "keymaps/default-macos.json",
            "keymaps/specific-overrides-macos.json",
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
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
    cx.update(|cx| -> Result<()> {
        let project = project.read(cx);
        let source = project
            .find_project_path(SOURCE, cx)
            .context("Fixture root")?;
        let store = project.worktree_store();
        ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 1);
        TrustedWorktrees::try_get_global(cx)
            .context("Missing test trust store")?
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
    let wide = Preview::new(output, false, project.clone(), app_state.clone(), cx)?;
    let server = servers.try_recv().context("Missing mock Rust server")?;
    serve(&server);
    wide.wide(cx)?;
    // Keep the project and the fake peer alive together while both native windows close.
    let narrow = Preview::new(output, true, project.clone(), app_state, cx)?;
    narrow.narrow(cx)?;
    narrow.close(cx)?;
    wide.close(cx)?;
    ensure!(paths.map(|path| fs.write_count_for_path(Path::new(path))) == writes);
    println!("Navigation left all fixture files unchanged");
    Ok(())
}
