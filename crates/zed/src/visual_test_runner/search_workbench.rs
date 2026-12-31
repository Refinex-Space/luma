use super::*;
use anyhow::ensure;
use editor::Editor;
use project::trusted_worktrees;
use serde_json::json;
use std::{env, fs};
use theme::ActiveTheme as _;

const INVENTORY_PATH: &str = "src/inventory.rs";
const PRICING_PATH: &str = "src/pricing.rs";
const PRICE_PATH: &str = "src/price.rs";
const DOUBLE_PATH: &str = "src/peak/plan.rs";
const ADD_PATH: &str = "src/standard/plan.rs";

const LIBRARY: &str = r#"pub struct Inventory {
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

    pub fn release(&mut self, quantity: u32) {
        self.available += quantity;
        self.reserved -= quantity;
    }
}

fn subtotal(units: u32, rate: u32) -> u32 {
    units * rate
}

fn quote(count: u32) -> u32 {
    let cost = subtotal(count, 15);
    cost
}

fn shipment(boxes: u32) -> u32 {
    let postage = crate::pricing::shipping_fee(boxes);
    postage
}

use crate::price::Price;

fn calculate(rate: &dyn Price, amount: i32) -> i32 {
    let value = rate.scale(amount);
    value
}
"#;

const PRICING: &str = r#"pub fn shipping_fee(packages: u32) -> u32 {
    let handling = 250;
    handling + packages * 35
}
mod wholesale {
    pub fn shipping_fee(packages: u32) -> u32 { packages * 20 }
}
"#;

const PRICE: &str = r#"pub trait Price {
    fn scale(&self, input: i32) -> i32;
}
"#;

const DOUBLE: &str = r#"use crate::price::Price;

pub struct Double;

impl Price for Double {
    fn scale(&self, input: i32) -> i32 {
        input * 2
    }
}
"#;

const ADD: &str = r#"use crate::price::Price;

pub struct Add;

impl Price for Add {
    fn scale(&self, input: i32) -> i32 {
        input + 1
    }
}
"#;

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && ["dark", "light", "compact"]
                .iter()
                .any(|dir| output.ends_with(dir)),
        "Expected a light, dark or compact output directory"
    );
    fs::create_dir_all(output)?;
    let sandbox = tempfile::Builder::new().prefix("luma-search-").tempdir()?;
    let home = sandbox.path().canonicalize()?;
    let root = home.join("warehouse");
    fs::create_dir_all(root.join("src/peak"))?;
    fs::create_dir_all(root.join("src/standard"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='warehouse'\nversion='0.1.0'\n[lib]\npath='src/lib.rs'\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        "mod inventory; mod price; mod pricing; mod peak { pub mod plan; } mod standard { pub mod plan; }\n",
    )?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(root.join(INVENTORY_PATH), LIBRARY)?;
    fs::write(root.join(PRICING_PATH), PRICING)?;
    fs::write(root.join(PRICE_PATH), PRICE)?;
    fs::write(root.join(DOUBLE_PATH), DOUBLE)?;
    fs::write(root.join(ADD_PATH), ADD)?;
    fs::write(
        root.join("tests/inventory_test.rs"),
        "use warehouse::Inventory;\n\nfn check(stock: Inventory) {\n    assert!(stock.available > 0);\n}\n",
    )?;
    fs::write(
        root.join("src/summary.rs"),
        "pub fn summary(available: u32) -> String {\n    format!(\"{available} units\")\n}\n",
    )?;
    fs::write(
        root.join("README.txt"),
        "Warehouse\n\nInventory tracks available and reserved stock.\n",
    )?;
    // SAFETY: the runner sets its private directories before GPUI starts any thread.
    unsafe {
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        env::set_var("GIT_ALLOW_PROTOCOL", "file");
    }
    ensure!(
        paths::settings_file().starts_with(&home) && paths::data_dir().starts_with(&home),
        "Expected isolated search settings"
    );
    ui::i18n::init(if output.ends_with("dark") {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    run_visual_tests(root, false)
}

fn fixture_range(source: &str, symbol: &str) -> Result<lsp::Range> {
    fixture_occurrence(source, symbol, 0)
}

fn fixture_occurrence(source: &str, symbol: &str, occurrence: usize) -> Result<lsp::Range> {
    let (row, prefix) = source
        .lines()
        .enumerate()
        .filter_map(|(row, line)| line.split_once(symbol).map(|(prefix, _)| (row, prefix)))
        .nth(occurrence)
        .with_context(|| format!("Missing warehouse fixture symbol {symbol}"))?;
    let row = u32::try_from(row)?;
    let column = prefix.encode_utf16().count();
    Ok(lsp::Range::new(
        lsp::Position::new(row, column.try_into()?),
        lsp::Position::new(row, (column + symbol.encode_utf16().count()).try_into()?),
    ))
}

fn pricing_links(root: &Path, server: &lsp::FakeLanguageServer) -> Result<()> {
    let location = |path: &str, source: &str, symbol: &str| -> Result<_> {
        Ok(lsp::Location::new(
            lsp::Uri::from_file_path(root.join(path))
                .ok()
                .context("Invalid warehouse fixture path")?,
            fixture_range(source, symbol)?,
        ))
    };
    let call = location(INVENTORY_PATH, LIBRARY, "shipping_fee")?;
    let definition = location(PRICING_PATH, PRICING, "shipping_fee")?;
    let dynamic_call = location(INVENTORY_PATH, LIBRARY, "scale")?;
    let declaration = location(PRICE_PATH, PRICE, "scale")?;
    let implementations = [
        location(ADD_PATH, ADD, "scale")?,
        location(DOUBLE_PATH, DOUBLE, "scale")?,
    ];
    server.set_request_handler::<lsp::request::GotoDefinition, _, _>({
        let call = call.clone();
        let definition = definition.clone();
        let dynamic_call = dynamic_call.clone();
        let declaration = declaration.clone();
        move |params, _| {
            let target = params.text_document_position_params;
            let reply = [(&call, &definition), (&dynamic_call, &declaration)]
                .into_iter()
                .find(|(site, _)| {
                    target.text_document.uri == site.uri && target.position == site.range.start
                })
                .map(|(_, destination)| lsp::GotoDefinitionResponse::Scalar(destination.clone()));
            async move { Ok(reply) }
        }
    });
    server.set_request_handler::<lsp::request::GotoImplementation, _, _>({
        let implementations = implementations.clone();
        move |params, _| {
            let target = params.text_document_position_params;
            let reply = (target.text_document.uri == declaration.uri
                && target.position == declaration.range.start)
                .then(|| lsp::GotoDefinitionResponse::Array(implementations.to_vec()));
            async move { Ok(reply) }
        }
    });
    server.set_request_handler::<lsp::request::References, _, _>(move |params, _| {
        let target = params.text_document_position;
        let matches = |site: &lsp::Location| {
            target.text_document.uri == site.uri && target.position == site.range.start
        };
        let reply = if matches(&definition) {
            Some(vec![call.clone()])
        } else if implementations.iter().any(matches) {
            Some(vec![dynamic_call.clone()])
        } else {
            None
        };
        async move { Ok(reply) }
    });
    Ok(())
}

fn settle(cx: &mut VisualTestAppContext) {
    for _ in 0..12 {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(6));
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let (width, height) = if compact { (700., 584.) } else { (1300., 860.) };
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme": theme, "ui_language": if ui::is_chinese() {"zh-CN"} else {"en"},
        "git": {"auto_fetch":{"enabled":false}},
        "toolbar": {"quick_actions": true, "code_actions": true},
        "jupyter": {"enabled": false},
        "project_panel":{"default_width":228, "auto_reveal_entries":false},
        "maven":{"auto_import":false,"offline":true},
        "title_bar":{"show_sign_in":false}, "code_quality":{"automatic":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    app_state.languages.add(language::rust_lang());
    app_state.languages.add(language::json_lang());
    app_state.languages.add(language::keybinding_context_lang());
    let mut servers = app_state.languages.register_fake_lsp(
        "Rust",
        language::FakeLspAdapter {
            name: "warehouse-pricing",
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                definition_provider: Some(lsp::OneOf::Left(true)),
                implementation_provider: Some(lsp::ImplementationProviderCapability::Simple(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    app_state.languages.add(Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "regex".into(),
            ..Default::default()
        },
        None,
    )));
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        keymap_editor::init(cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
        project_symbols::init_with_search(cx, Some(|| Box::new(zed_actions::search::FindSymbol)));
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
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let path = spring::wait_for(cx, 10, "search fixture", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join(INVENTORY_PATH), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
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
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(workspace.downgrade(), context))?;
    let (bar, open) = handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let bar = cx.new(|cx| {
                search::BufferSearchBar::new(
                    Some(workspace.project().read(cx).languages().clone()),
                    window,
                    cx,
                )
            });
            let toolbar = workspace.active_pane().read(cx).toolbar().clone();
            toolbar.update(cx, |toolbar, cx| {
                toolbar.add_item(bar.clone(), window, cx);
                let actions = cx.new(|cx| {
                    super::editor_controls::quick_action_bar::QuickActionBar::new(
                        bar.clone(),
                        workspace,
                        cx,
                    )
                });
                toolbar.add_item(actions, window, cx);
            });
            search::find_panel::add_to_workspace(workspace, window, cx);
            workspace.add_panel(panel, window, cx);
            if !compact {
                workspace.open_panel::<ProjectPanel>(window, cx);
            }
            (bar, workspace.open_path(path, None, true, window, cx))
        })
    })?;
    cx.foreground_executor.block_test(open)?;
    let shot = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        settle(cx);
        cx.update_window(handle.into(), |_, window, _| {
            ensure!(!window.is_window_active(), "{name} activated the window");
            window.refresh();
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name} active=false");
        Ok(())
    };
    let press = |keys: &str, cx: &mut VisualTestAppContext| {
        cx.simulate_keystrokes(handle.into(), keys);
        settle(cx);
    };
    let input = |text: &str, cx: &mut VisualTestAppContext| {
        cx.simulate_input(handle.into(), text);
        settle(cx);
    };
    let modal = |cx: &mut VisualTestAppContext| {
        handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })
    };
    shot("01-editor", cx)?;
    let store = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).worktree_store()
    });
    let tree = workspace
        .read_with(cx, |workspace, cx| workspace.active_project_path(cx))
        .context("No active Rust file")?
        .worktree_id;
    if cx.read(|cx| trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(&store, cx)) {
        cx.dispatch_action(
            handle.into(),
            zed_actions::search::OpenFindInFiles {
                query: "self.available < $limit:identifier$".to_owned(),
                context: zed_actions::search::FindContext::Structural,
                replacement: Some("$limit$ > self.available".to_owned()),
                ..Default::default()
            },
        );
        press("alt-shift-enter enter", cx);
        ensure!(
            modal(cx)?,
            "Restricted worktree cannot apply structural edits"
        );
        shot("01-restricted", cx)?;
        press("escape", cx);
    }
    cx.update(|cx| -> Result<()> {
        let trust =
            trusted_worktrees::TrustedWorktrees::try_get_global(cx).context("No worktree trust")?;
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [trusted_worktrees::PathTrust::Worktree(tree)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
        Ok(())
    })?;
    settle(cx);
    let source = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("Missing editor")?;
    let server = spring::wait_for(cx, 5, "warehouse language server", |_| {
        Ok(servers.try_recv().ok())
    })?;
    pricing_links(root, &server)?;
    let action_title = if ui::is_chinese() {
        "将 reserved 字段设为公开"
    } else {
        "Make reserved public"
    };
    let inventory_uri = lsp::Uri::from_file_path(root.join(INVENTORY_PATH))
        .ok()
        .context("inventory path")?;
    server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(move |params, _| {
        let source = inventory_uri.clone();
        async move {
            if params.text_document.uri != source || params.range.start.line != 2 {
                return Ok(None);
            }
            let start = lsp::Position::new(2, 4);
            Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                lsp::CodeAction {
                    title: action_title.to_string(),
                    kind: Some(lsp::CodeActionKind::QUICKFIX),
                    edit: Some(lsp::WorkspaceEdit {
                        changes: Some(
                            [(
                                source,
                                vec![lsp::TextEdit {
                                    range: lsp::Range::new(start, start),
                                    new_text: "pub ".to_owned(),
                                }],
                            )]
                            .into_iter()
                            .collect(),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )]))
        }
    });
    let wait_for_sync = |file: &str, cx: &VisualTestAppContext| {
        let path = root.join(file);
        spring::wait_for(cx, 5, &format!("synchronization of {file}"), |cx| {
            let project = workspace.read(cx).project().read(cx);
            let buffer = project
                .find_project_path(&path, cx)
                .and_then(|path| project.get_open_buffer(&path, cx));
            Ok(buffer.and_then(|buffer| {
                project
                    .lsp_store()
                    .read(cx)
                    .current_document_version(buffer.read(cx), server.server.server_id())
            }))
        })
    };
    wait_for_sync(INVENTORY_PATH, cx)?;
    let select = |offset: usize, cx: &mut VisualTestAppContext| {
        let offset = editor::MultiBufferOffset(offset);
        handle.update(cx, |_, window, cx| {
            source.update(cx, |editor, cx| {
                editor.change_selections(
                    editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges([offset..offset]),
                );
                window.focus(&editor.focus_handle(cx), cx);
            });
        })
    };
    let offset = LIBRARY
        .find("< quantity")
        .context("Missing parameter read")?
        + 2;
    select(offset, cx)?;
    cx.dispatch_action(handle.into(), editor::actions::ShowValueSources);
    shot("01-value-sources", cx)?;
    ensure!(modal(cx)?, "No local source picker");
    press("escape", cx);
    cx.dispatch_action(handle.into(), editor::actions::ShowValueSinks);
    shot("01-value-uses", cx)?;
    ensure!(modal(cx)?, "No local uses picker");
    press("escape", cx);
    select(LIBRARY.rfind("cost").context("Missing call result")?, cx)?;
    cx.dispatch_action(handle.into(), editor::actions::ShowValueSources);
    shot("01-call-sources", cx)?;
    ensure!(modal(cx)?, "No call source picker");
    input("subtotal", cx);
    shot("01-call-filtered", cx)?;
    press("down down alt-p", cx);
    shot("01-call-preview", cx)?;
    press("alt-p escape", cx);
    select(
        LIBRARY
            .rfind("postage")
            .context("Missing shipping fee result")?,
        cx,
    )?;
    let alternative = fixture_occurrence(PRICING, "shipping_fee", 1)?;
    let uri = lsp::Uri::from_file_path(root.join(PRICING_PATH))
        .ok()
        .context("Invalid rate fixture path")?;
    let candidates = [fixture_range(PRICING, "shipping_fee")?, alternative]
        .map(|range| lsp::Location::new(uri.clone(), range));
    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(move |_, _| {
        let reply = lsp::GotoDefinitionResponse::Array(candidates.to_vec());
        async move { Ok(Some(reply)) }
    });
    cx.dispatch_action(handle.into(), editor::actions::ShowValueSources);
    shot("01-value-partial", cx)?;
    ensure!(modal(cx)?, "No explanation for ambiguous definitions");
    press("escape", cx);
    pricing_links(root, &server)?;
    cx.dispatch_action(handle.into(), editor::actions::ShowValueSources);
    wait_for_sync(PRICING_PATH, cx)?;
    shot("01-cross-sources", cx)?;
    ensure!(modal(cx)?, "No cross-file source picker");
    input(PRICING_PATH, cx);
    shot("01-cross-filtered", cx)?;
    press("alt-p", cx);
    shot("01-cross-preview", cx)?;
    ensure!(
        modal(cx)?
            && workspace.read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                == Some(source.clone()),
        "Preview navigated away from inventory"
    );
    press("enter", cx);
    ensure!(!modal(cx)?, "Cross-file source picker did not close");
    let expression = "handling + packages * 35";
    let start = fixture_range(PRICING, expression)?.start;
    let pricing = root.join(PRICING_PATH);
    spring::wait_for(
        cx,
        5,
        "the shipping fee expression in src/pricing.rs",
        |cx| {
            Ok(spring::selected(
                workspace.read(cx),
                &pricing,
                start,
                expression,
                cx,
            ))
        },
    )?;
    shot("01-cross-jump", cx)?;
    press("cmd-w", cx);
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            == Some(source.clone()),
        "Closing pricing did not restore the inventory editor"
    );
    for (name, path, document, expression, preview, jump) in [
        (
            "Double",
            DOUBLE_PATH,
            DOUBLE,
            "input * 2",
            "01-dispatch-preview",
            "01-dispatch-jump",
        ),
        (
            "Add",
            ADD_PATH,
            ADD,
            "input + 1",
            "01-dispatch-alternate",
            "01-dispatch-alternate-jump",
        ),
    ] {
        select(LIBRARY.rfind("value").context("Missing price result")?, cx)?;
        cx.dispatch_action(handle.into(), editor::actions::ShowValueSources);
        wait_for_sync(DOUBLE_PATH, cx)?;
        wait_for_sync(ADD_PATH, cx)?;
        settle(cx);
        ensure!(modal(cx)?, "No implementation picker");
        if name == "Double" {
            cx.dispatch_action(handle.into(), picker::SetPreviewHidden);
            press("down down down", cx);
            shot("01-dispatch-sources", cx)?;
            input(name, cx);
            shot("01-dispatch-filtered", cx)?;
            press("alt-p", cx);
        } else {
            cx.dispatch_action(handle.into(), picker::SetPreviewRight);
            input(name, cx);
            press("cmd-a backspace", cx);
            input("missing-implementation", cx);
            press("enter", cx);
            ensure!(modal(cx)?, "An empty result confirmed a stale candidate");
            shot("01-dispatch-empty", cx)?;
            press("cmd-a", cx);
            input(name, cx);
        }
        press("down up", cx);
        shot(preview, cx)?;
        ensure!(
            modal(cx)?
                && workspace.read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                    == Some(source.clone()),
            "Candidate preview changed the active editor"
        );
        press("enter", cx);
        ensure!(!modal(cx)?, "Candidate picker did not close");
        let start = fixture_range(document, expression)?.start;
        let target = root.join(path);
        spring::wait_for(cx, 5, path, |cx| {
            Ok(spring::selected(
                workspace.read(cx),
                &target,
                start,
                expression,
                cx,
            ))
        })?;
        shot(jump, cx)?;
        press("cmd-w", cx);
        ensure!(
            workspace.read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                == Some(source.clone()),
            "Closing {name} did not restore the inventory editor"
        );
    }
    cx.dispatch_action(
        handle.into(),
        zed_actions::search::OpenFindInFiles {
            query: "self.available < $limit:identifier$".to_owned(),
            context: zed_actions::search::FindContext::Structural,
            replacement: Some("$limit$ > self.available".to_owned()),
            ..Default::default()
        },
    );
    shot("01-structural", cx)?;
    press("alt-shift-enter", cx);
    shot("01-structural-confirm", cx)?;
    press("enter", cx);
    ensure!(!modal(cx)?, "Structural replacement did not finish");
    let result = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("No structural result")?;
    ensure!(
        result.read_with(cx, |editor, cx| editor
            .text(cx)
            .contains("quantity > self.available")),
        "Missing structural substitution"
    );
    shot("01-structural-result", cx)?;
    press("cmd-z", cx);
    ensure!(
        result.read_with(cx, |editor, cx| editor
            .text(cx)
            .contains("self.available < quantity")),
        "Missing structural undo"
    );
    press("cmd-w", cx);
    press("cmd-alt-o", cx);
    ensure!(
        modal(cx)?,
        "Project symbols shortcut did not open the unified search"
    );
    input("summary", cx);
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let index = cx.update(|cx| project::symbol_index::SymbolIndex::shared(project.clone(), cx));
    spring::wait_for(cx, 10, "unopened project symbol", |cx| {
        let index = index.read(cx);
        let progress = index.progress();
        if progress.building {
            return Ok(None);
        }
        let project = project.read(cx);
        let path = project
            .find_project_path(root.join("src/summary.rs"), cx)
            .context("Missing summary file")?;
        let allowed = project::symbol_index::navigation_scope(project, false, cx);
        let versions = index.analysis_versions();
        let matches = index.snapshot().search(
            project::symbol_index::SymbolQuery {
                text: "summary",
                types: true,
                members: true,
                include_ignored: false,
                limit: 20,
                excluded: &Default::default(),
            },
            &Default::default(),
        );
        let found = matches
            .iter()
            .any(|item| item.symbol.path == path && item.is_current(project, cx));
        let current = versions.is_current(path.worktree_id, project, cx);
        let eligible = allowed(&path);
        ensure!(
            found && current && eligible,
            "Unopened declaration unavailable. Root {:?}, candidates {}, found {found}, current {current}, eligible {eligible}",
            index.roots(),
            matches.len()
        );
        Ok(Some(()))
    })?;
    shot("01-symbols", cx)?;
    press("alt-p", cx);
    shot("01-symbol-preview", cx)?;
    press("enter", cx);
    spring::wait_for(cx, 5, "jump to the unopened symbol", |cx| {
        Ok(workspace
            .read(cx)
            .active_project_path(cx)
            .filter(|path| path.path.as_unix_str() == "src/summary.rs"))
    })?;
    shot("01-symbol-jump", cx)?;
    press("cmd-w", cx);
    cx.dispatch_action(handle.into(), zed_actions::search::FindClass);
    input("Inv", cx);
    shot("01-classes", cx)?;
    press("escape", cx);
    cx.simulate_click(
        handle.into(),
        point(px(width - 47.), px(17.)),
        Modifiers::none(),
    );
    shot("01a-title-search", cx)?;
    ensure!(modal(cx)?, "Title bar search button did not open");
    press("escape", cx);
    cx.dispatch_action(handle.into(), zed_actions::search::ToggleFindPanel);
    shot("01b-find-panel", cx)?;
    press("escape", cx);
    press("shift shift", cx);
    ensure!(modal(cx)?, "Double Shift did not open Search Everywhere");
    shot("02-recent", cx)?;
    input("inventory", cx);
    shot("03-everywhere", cx)?;
    press("tab tab", cx);
    shot("04-files", cx)?;
    press("tab tab", cx);
    press("cmd-a", cx);
    input("find", cx);
    shot("05-actions", cx)?;
    press("escape", cx);
    ensure!(!modal(cx)?, "Search Everywhere did not dismiss");
    let selection = |cx: &VisualTestAppContext| {
        source.read_with(cx, |editor, _| {
            let range = editor.selections.newest_anchor();
            range.start..range.end
        })
    };
    let before = selection(cx);
    for palette in [false, true] {
        if palette {
            cx.dispatch_action(handle.into(), zed_actions::command_palette::Toggle);
        } else {
            cx.dispatch_action(handle.into(), zed_actions::search::FindAction);
        }
        settle(cx);
        input("editor: select all", cx);
        shot(if palette { "05d-command" } else { "05a-action" }, cx)?;
        cx.dispatch_action(handle.into(), menu::SecondaryConfirm);
        settle(cx);
        ensure!(
            modal(cx)?
                && workspace.read_with(cx, |ws, cx| ws.active_item_as::<Editor>(cx).is_none())
                && selection(cx) == before,
            "Editing a shortcut should preserve the original selection and open the binding dialog"
        );
        shot(
            if palette {
                "05e-command-binding"
            } else {
                "05b-action-binding"
            },
            cx,
        )?;
        cx.dispatch_action(handle.into(), menu::Cancel);
        settle(cx);
        ensure!(!modal(cx)?, "Shortcut editor did not dismiss");
        if !palette {
            shot("05c-keymap", cx)?;
        }
        press("cmd-w", cx);
        ensure!(
            workspace.read_with(cx, |ws, cx| ws.active_item_as::<Editor>(cx))
                == Some(source.clone())
                && selection(cx) == before,
            "Closing the keymap did not restore the source editor"
        );
    }
    press("cmd-f cmd-a", cx);
    input("available", cx);
    ensure!(
        bar.read_with(cx, |bar, cx| !bar.is_dismissed()
            && bar.query(cx) == "available"),
        "Find bar lost focus"
    );
    shot("06-find", cx)?;
    press("cmd-r", cx);
    input("remaining", cx);
    shot("07-replace", cx)?;
    press("escape", cx);
    press("cmd-shift-f cmd-a", cx);
    ensure!(modal(cx)?, "Find in Files did not open");
    input("available", cx);
    press("down", cx);
    shot("08-find-files", cx)?;
    press("cmd-a", cx);
    input("nowhere", cx);
    shot("08a-empty", cx)?;
    press("cmd-a alt-x", cx);
    input("(", cx);
    shot("08b-invalid", cx)?;
    press("alt-x cmd-a", cx);
    input("available", cx);
    press("down", cx);
    press("cmd-shift-r tab", cx);
    input("remaining", cx);
    press("alt-delete down", cx);
    shot("09-replace-files", cx)?;
    press("alt-shift-enter", cx);
    shot("10-confirm", cx)?;
    press("escape", cx);
    ensure!(modal(cx)?, "Escape should cancel confirmation first");
    press("alt-shift-enter", cx);
    press("alt-shift-enter", cx);
    ensure!(
        modal(cx)?,
        "Repeating the shortcut must not confirm the batch"
    );
    press("enter", cx);
    shot("11-replaced", cx)?;
    ensure!(!modal(cx)?, "Replacement did not complete");
    let results = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("Expected a result editor")?;
    ensure!(
        results.read_with(cx, |editor, cx| editor.text(cx).contains("remaining")),
        "Missing replacement"
    );
    press("cmd-z", cx);
    ensure!(
        !results.read_with(cx, |editor, cx| editor.text(cx).contains("remaining")),
        "Undo failed"
    );
    shot("12-undo", cx)?;
    press("cmd-shift-f cmd-a", cx);
    input("reserved", cx);
    press("cmd-enter", cx);
    ensure!(!modal(cx)?, "Find in Files did not hand off results");
    shot("13-find-panel", cx)?;
    press("down down enter", cx);
    let selected = workspace.read_with(cx, |workspace, cx| {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let selection = editor.selections.newest_anchor();
        let selected: String = snapshot
            .text_for_range(selection.start..selection.end)
            .collect();
        Some((
            workspace
                .active_project_path(cx)?
                .path
                .as_unix_str()
                .to_owned(),
            selected,
        ))
    });
    ensure!(
        selected == Some(("src/inventory.rs".into(), "reserved".into())),
        "Expected the exact occurrence in the source editor"
    );
    shot("14-jump", cx)?;
    let document = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("source editor for actions")?;
    let code_action = |cx: &VisualTestAppContext| {
        document.read_with(cx, |editor, _| {
            let menu = editor.context_menu().borrow();
            let editor::code_context_menus::CodeContextMenu::CodeActions(actions) =
                menu.as_ref()?
            else {
                return None;
            };
            Some(actions.actions.get(0)?.menu_label())
        })
    };
    press("alt-enter", cx);
    shot("14b-action-keyboard", cx)?;
    ensure!(
        code_action(cx).as_deref() == Some(action_title),
        "Keyboard action did not match the field"
    );
    press("escape", cx);
    let field = point(px(415.), px(174.));
    cx.simulate_mouse_down(
        handle.into(),
        field,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        handle.into(),
        field,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    shot("14c-editor-menu", cx)?;
    ensure!(
        document.read_with(cx, |editor, _| editor.has_mouse_context_menu()),
        "No editor menu"
    );
    press("alt-enter", cx);
    shot("14c-menu-action", cx)?;
    ensure!(
        code_action(cx).as_deref() == Some(action_title)
            && !document.read_with(cx, |editor, _| editor.has_mouse_context_menu()),
        "Editor menu did not use the same field"
    );
    press("escape", cx);
    cx.simulate_mouse_down(
        handle.into(),
        field,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        handle.into(),
        field,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    settle(cx);
    ensure!(
        document.read_with(cx, |editor, _| editor.has_mouse_context_menu()),
        "Second context menu did not open"
    );
    // The compact window has less room below the field, so the menu shifts up.
    let entry = point(px(475.), px(if compact { 550. } else { 587. }));
    cx.simulate_click(handle.into(), entry, Modifiers::none());
    shot("14c-menu-click", cx)?;
    ensure!(
        code_action(cx).as_deref() == Some(action_title)
            && !document.read_with(cx, |editor, _| editor.has_mouse_context_menu()),
        "Clicking Show Code Actions did not replace the editor menu"
    );
    press("escape", cx);
    for (palette, frame) in [(false, "14d-action-search"), (true, "14e-action-palette")] {
        if palette {
            cx.dispatch_action(handle.into(), zed_actions::command_palette::Toggle);
        } else {
            cx.dispatch_action(handle.into(), zed_actions::search::FindAction);
        }
        input("editor: toggle code actions", cx);
        shot(frame, cx)?;
        press("enter", cx);
        ensure!(
            code_action(cx).as_deref() == Some(action_title),
            "Different action after {frame}"
        );
        press("escape", cx);
    }
    document.update(cx, |editor, cx| {
        editor.set_read_only(true);
        cx.notify();
    });
    cx.dispatch_action(handle.into(), zed_actions::search::FindAction);
    input("editor: toggle code actions", cx);
    shot("14f-read-only", cx)?;
    press("enter", cx);
    ensure!(
        modal(cx)? && code_action(cx).is_none(),
        "Read-only action was not blocked"
    );
    press("escape", cx);
    document.update(cx, |editor, cx| {
        editor.set_read_only(false);
        cx.notify();
    });
    settle(cx);
    let before = document.read_with(cx, |editor, cx| editor.text(cx));
    let expected = before.replacen("    reserved: u32", "    pub reserved: u32", 1);
    ensure!(expected != before, "The original field must be private");
    cx.simulate_click(handle.into(), point(px(307.), px(91.)), Modifiers::none());
    shot("14g-toolbar-action", cx)?;
    ensure!(
        code_action(cx).as_deref() == Some(action_title)
            && document.read_with(cx, |editor, _| matches!(
                editor.context_menu_origin(),
                Some(editor::code_context_menus::ContextMenuOrigin::QuickActionBar)
            )),
        "Toolbar action did not address the selected field"
    );
    press("enter", cx);
    shot("14h-action-applied", cx)?;
    ensure!(
        document.read_with(cx, |editor, cx| editor.text(cx)) == expected,
        "The quick fix must edit only the selected field"
    );
    press("cmd-z", cx);
    shot("14i-action-undo", cx)?;
    ensure!(
        document.read_with(cx, |editor, cx| editor.text(cx)) == before,
        "Undo must restore the original document in one step"
    );
    let (original, original_count, empty) = handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let original = workspace.active_pane().clone();
            let count = original.read(cx).items_len();
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .context("jump editor")?;
            let empty = workspace.split_pane(
                original.clone(),
                workspace::SplitDirection::Right,
                window,
                cx,
            );
            editor.focus_handle(cx).focus(window, cx);
            anyhow::Ok((original, count, empty))
        })
    })??;
    shot("14a-split-layout", cx)?;
    handle.update(cx, |_, window, cx| {
        let workspace = workspace.read(cx);
        ensure!(
            workspace.active_pane() == &original,
            "Original pane did not regain focus"
        );
        ensure!(
            original.read(cx).has_focus(window, cx),
            "No input in the original pane"
        );
        ensure!(
            empty.focus_handle(cx).is_rendered(window),
            "Empty pane was never mounted"
        );
        ensure!(
            workspace
                .find_pane_in_direction(workspace::SplitDirection::Right, cx)
                .as_ref()
                == Some(&empty),
            "No right pane at the current cursor"
        );
        ensure!(
            window.is_action_available(&workspace::ActivatePaneRight, cx),
            "No right navigation handler"
        );
        anyhow::Ok(())
    })??;
    cx.dispatch_action(handle.into(), workspace::ActivatePaneRight);
    settle(cx);
    shot("15-empty-split", cx)?;
    ensure!(
        handle.update(cx, |_, window, cx| {
            workspace.read(cx).active_pane() == &empty
                && empty.focus_handle(cx).is_focused(window)
                && empty.read(cx).items_len() == 0
        })?,
        "Directional navigation did not activate the empty split"
    );
    press("shift shift", cx);
    ensure!(modal(cx)?, "Search did not open from the empty split");
    press("escape", cx);
    ensure!(
        handle.update(cx, |_, window, cx| empty
            .focus_handle(cx)
            .is_focused(window))?,
        "Dismissing search did not restore the empty split"
    );
    cx.dispatch_action(handle.into(), workspace::NewFile);
    settle(cx);
    input("let ready = true;", cx);
    ensure!(
        handle.update(cx, |_, window, cx| {
            workspace.read(cx).active_pane() == &empty
                && original.read(cx).items_len() == original_count
                && empty.read(cx).items_len() == 1
                && workspace
                    .read(cx)
                    .active_item_as::<Editor>(cx)
                    .is_some_and(|editor| {
                        editor.focus_handle(cx).is_focused(window)
                            && editor.read(cx).text(cx) == "let ready = true;"
                    })
        })?,
        "New file and first input must belong to the selected split"
    );
    shot("16-split-input", cx)?;
    cx.background_executor.forbid_parking();
    Ok(())
}
