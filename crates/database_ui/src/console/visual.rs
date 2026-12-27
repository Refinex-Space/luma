use super::*;
use crate::{
    Saved, add_to_workspace,
    search::visual::{self, press, pump},
};
use anyhow::{Context as _, Result, ensure};
use assets::Assets;
use database_core::{FilterOperator, TableFilter, TableView};
use gpui::{HeadlessAppContext, size};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use workspace::{Workspace, dock::PanelSizeState};

#[test]
#[ignore = "macOS Metal, sqlite3 and VISUAL_TEST_OUTPUT_DIR"]
fn database_search_visual_sqlite_workbench() -> Result<()> {
    let output = match env::var_os("VISUAL_TEST_OUTPUT_DIR") {
        Some(path) => {
            let path = PathBuf::from(path);
            std::fs::create_dir_all(&path)?;
            Some(path)
        }
        None if env::var_os("LUMA_DB_TIMING_ONLY").is_some() => None,
        None => anyhow::bail!(
            "Set VISUAL_TEST_OUTPUT_DIR for screenshots or LUMA_DB_TIMING_ONLY for timings"
        ),
    };
    let output = output.as_deref();
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("warehouse.sqlite");
    let columns = (1..=104)
        .map(|index| format!("field_{index:03} TEXT"))
        .collect::<Vec<_>>()
        .join(", ");
    let fields = (1..=104)
        .map(|index| format!("printf('R%03d-C{index:03}', id)"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("
        CREATE TABLE orders (id INTEGER, region TEXT, customer TEXT, total INTEGER, note TEXT, PRIMARY KEY(id,region));
        WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<100000)
        INSERT INTO orders SELECT id, CASE WHEN id%2 THEN '华东' ELSE '华北' END, printf('Customer %06d', id), id * 13,
           CASE id%4 WHEN 1 THEN NULL WHEN 2 THEN '' WHEN 3 THEN 'NULL' ELSE 'Ready' END FROM ids;
        CREATE VIEW orders_pending AS SELECT * FROM orders WHERE note IS NULL;
        CREATE TABLE order_archive_年度销售明细与配送记录(id INTEGER);
        CREATE TABLE wide_inventory({columns});
        INSERT INTO wide_inventory SELECT {fields} FROM orders LIMIT 100;");
    ensure!(
        futures::executor::block_on(
            util::command::Command::new("sqlite3")
                .arg(&file)
                .arg(sql)
                .status()
        )?
        .success()
    );
    let source = Source {
        id: uuid::Uuid::new_v4(),
        name: "Warehouse".into(),
        engine: Engine::Sqlite,
        database: file.to_string_lossy().into_owned(),
        port: 0,
        host: String::new(),
        user: String::new(),
        tls: false.into(),
        ca_cert: String::new(),
        production: false,
        read_only: false,
        route: Default::default(),
    };
    let large = env::var_os("LUMA_DB_LARGE").is_some();
    let small = env::var_os("LUMA_DB_SMALL").is_some();
    let light = env::var_os("LUMA_DB_LIGHT").is_some();
    ui::i18n::init(if light {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_apple::AppleTextSystem::new()),
        Arc::new(Assets),
        || {
            Ok(Some(Box::new(
                gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
            )))
        },
    );
    cx.allow_parking();
    let app = cx.update(|cx| {
        Assets.load_fonts(cx)?;
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(crate::tests::Audit(directory.path().join("audit.log")));
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(Arc::new(
            credentials_provider::test_support::FakeCredentialsProvider::default(),
        )));
        let app = workspace::AppState::test(cx);
        gpui_tokio::init(cx);
        editor::init(cx);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(
            cx,
            registry.get(if light { "Luma Light" } else { "Luma Dark" })?,
        );
        anyhow::Ok(app)
    })?;
    let theme_name = if light { "Luma Light" } else { "Luma Dark" };
    let settings = serde_json::json!({"theme":theme_name});
    cx.update(|cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).result()
        })
    })?;
    let viewport = if small {
        size(px(960.), px(640.))
    } else if large {
        size(px(1920.), px(1080.))
    } else {
        size(px(1280.), px(800.))
    };
    let window = cx.open_window(viewport, |window, cx| {
        let project = project::Project::local(
            app.client.clone(),
            app.managed_resources.clone(),
            app.user_store.clone(),
            app.languages.clone(),
            app.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        );
        let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
        cx.new(|cx| workspace::MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.update(&mut cx, |multi, window, cx| {
        let workspace = multi.workspace().clone();
        workspace.update(cx, |workspace, cx| {
            add_to_workspace(workspace, window, cx);
            workspace.focus_panel::<DatabasePanel>(window, cx);
            workspace.set_panel_size_state::<DatabasePanel>(
                PanelSizeState {
                    size: Some(px(if small {
                        240.
                    } else if large {
                        360.
                    } else {
                        260.
                    })),
                    flex: None,
                },
                window,
                cx,
            );
        });
        workspace
    })?;
    let handle: gpui::AnyWindowHandle = window.into();
    let panel = workspace
        .read_with(&cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .context("Database panel")?;
    pump(&mut cx, |cx| !panel.read(cx).loading)?;
    cx.update(|cx| {
        theme::GlobalTheme::update_theme(cx, theme::ThemeRegistry::global(cx).get(theme_name)?);
        anyhow::Ok(())
    })?;
    capture(&mut cx, handle, output, "empty")?;
    let saved = Saved {
        source: source.clone(),
        credential: false,
        group: String::new(),
    };
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.sources.push(saved.clone());
            panel.edit(Some(saved), false, window, cx);
        })
    })?;
    cx.run_until_parked();
    capture(&mut cx, handle, output, "connection-form")?;
    press(&mut cx, handle, "cmd-enter")?;
    pump(&mut cx, |cx| {
        panel
            .read(cx)
            .status
            .as_ref()
            .is_some_and(|(_, color)| *color == Color::Success)
    })?;
    capture(&mut cx, handle, output, "connection")?;
    press(&mut cx, handle, "escape")?;
    ensure!(
        panel.read_with(&cx, |panel, _| panel.form.is_none()),
        "Escape did not close connection form"
    );
    let started = Instant::now();
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.connect(source.clone(), String::new(), 0, window, cx);
        })
    })?;
    pump(&mut cx, |cx| {
        panel.read(cx).refresh.is_none() && panel.read(cx).session(&source).is_ok()
    })?;
    eprintln!("catalog ready {:?}", started.elapsed());
    capture(&mut cx, handle, output, "tree")?;
    eprintln!(
        "catalog presented, including three frames (PNG {}) {:?}",
        output.is_some(),
        started.elapsed()
    );
    let search = panel
        .read_with(&cx, |panel, _| panel.search.clone())
        .context("Search")?;
    let started = Instant::now();
    cx.update_window(handle, |_, window, cx| {
        search.update(cx, |search, cx| {
            search.input.focus_handle(cx).focus(window, cx);
            search
                .input
                .update(cx, |editor, cx| editor.set_text("order", window, cx));
        })
    })?;
    cx.run_until_parked();
    cx.advance_clock(Duration::from_millis(250));
    pump(&mut cx, |cx| search.read(cx).task.is_none())?;
    eprintln!("object search (virtual debounce) {:?}", started.elapsed());
    capture(&mut cx, handle, output, "search")?;
    press(&mut cx, handle, "escape")?;
    for name in ["wide_inventory", "orders", "query"] {
        let operation = if name == "query" {
            Operation::Query(
                "SELECT id, region, customer, total, note\nFROM orders WHERE id <= 25 ORDER BY id;"
                    .into(),
            )
        } else {
            Operation::Browse {
                object: name.into(),
                offset: 0,
            }
        };
        let started = Instant::now();
        cx.update_window(handle, |_, window, cx| {
            open(panel.clone(), source.clone(), operation, None, window, cx)
        })?;
        cx.run_until_parked();
        let view = workspace
            .read_with(&cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .context("Console")?;
        if name == "query" {
            cx.update_window(handle, |_, window, cx| {
                view.update(cx, |view, cx| view.run(false, false, window, cx))
            })?;
        }
        pump(&mut cx, |cx| view.read(cx).running.is_none())?;
        view.read_with(&cx, |view, _| {
            ensure!(view.page.is_some(), "No page for {name}: {:?}", view.error);
            ensure!(
                view.show_toolbar() == (name == "query"),
                "Grid and SQL search must use separate scopes"
            );
            anyhow::Ok(())
        })?;
        eprintln!("{name} rows ready {:?}", started.elapsed());
        capture(&mut cx, handle, output, name)?;
        match name {
            "orders" => {
                if !small {
                    press(&mut cx, handle, "cmd-alt-f")?;
                    let input = view
                        .read_with(&cx, |view, _| view.visual_filter())
                        .context("filter")?;
                    ensure!(
                        cx.update_window(handle, |_, window, cx| input
                            .focus_handle(cx)
                            .is_focused(window))?,
                        "Filter shortcut failed"
                    );
                    cx.update_window(handle, |_, window, cx| {
                        input.update(cx, |editor, cx| {
                            editor.set_text("id BETWEEN 99980 AND 100000", window, cx)
                        })
                    })?;
                    press(&mut cx, handle, "enter")?;
                    pump(&mut cx, |cx| {
                        view.read(cx)
                            .page
                            .as_ref()
                            .is_some_and(|page| page.rows.len() == 21)
                    })?;
                }

                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.apply_options(
                            TableView {
                                filters: vec![TableFilter {
                                    column: "id".into(),
                                    operator: FilterOperator::GreaterEqual,
                                    value: "99980".into(),
                                }],
                                ..TableView::default()
                            },
                            window,
                            cx,
                        );
                    })
                })?;
                pump(&mut cx, |cx| view.read(cx).running.is_none())?;
                ensure!(
                    view.read_with(&cx, |view, _| view
                        .page
                        .as_ref()
                        .is_some_and(|page| page.rows.len() == 21)),
                    "Expected 21 filtered rows"
                );
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| view.count_rows(window, cx))
                })?;
                pump(&mut cx, |cx| view.read(cx).matching_count() == Some(21))?;
                capture(&mut cx, handle, output, "filter")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.select(Selection::Cell(0, 2), true, window, cx);
                    })
                })?;
                capture(&mut cx, handle, output, "value")?;
                press(&mut cx, handle, "escape")?;
                ensure!(
                    view.read_with(&cx, |view, _| view.detail.is_none()),
                    "Escape did not close inspector"
                );
                cx.update_window(handle, |_, window, cx| {
                    open(
                        panel.clone(),
                        source.clone(),
                        Operation::Browse {
                            object: "orders".into(),
                            offset: 0,
                        },
                        None,
                        window,
                        cx,
                    )
                })?;
                cx.run_until_parked();
                ensure!(
                    workspace.read_with(&cx, |workspace, cx| workspace
                        .active_item_as::<Console>(cx)
                        .is_some_and(|current| current == view)),
                    "Object tab was not reused"
                );
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.selection = Some(Selection::Cell(0, 2));
                        view.edit_cell(window, cx);
                    })
                })?;
                ensure!(view.read_with(&cx, |view, _| view.edit.is_some()));
                capture(&mut cx, handle, output, "edit")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.stage_visual_edit("Reviewed customer", window, cx);
                        view.selection = Some(Selection::Cell(1, 2));
                        view.edit_cell(window, cx);
                        view.stage_visual_edit("Second customer", window, cx);
                    })
                })?;
                capture(&mut cx, handle, output, "pending")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| view.review_edits(window, cx))
                })?;
                pump(&mut cx, |cx| view.read(cx).running.is_none())?;
                ensure!(view.read_with(&cx, |view, _| view.pending.panel_open()));
                capture(&mut cx, handle, output, "review")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.cancel_edit(window, cx);
                        view.undo_edit(window, cx);
                        view.undo_edit(window, cx);
                    })
                })?;
                ensure!(view.read_with(&cx, |view, _| !view.has_drafts()));
            }
            "query" => {
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.editor.update(cx, |editor, cx| {
                            editor.set_text("SELECT * FROM missing_orders;", window, cx)
                        });
                        view.run(false, false, window, cx);
                    })
                })?;
                pump(&mut cx, |cx| view.read(cx).running.is_none())?;
                ensure!(view.read_with(&cx, |view, _| view.error.is_some()));
                ensure!(view.read_with(&cx, |view, _| {
                    view.page.as_ref().is_some_and(|page| page.rows.len() == 25)
                }));
                capture(&mut cx, handle, output, "error")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.toggle_output(OutputMode::Maximized, window, cx);
                    })
                })?;
                capture(&mut cx, handle, output, "maximized")?;
                cx.update_window(handle, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.toggle_output(OutputMode::Maximized, window, cx)
                    })
                })?;
            }
            _ => {
                let start = Instant::now();
                press(&mut cx, handle, "cmd-f")?;
                let input = view
                    .read_with(&cx, |view, _| {
                        view.finder.as_ref().map(|find| find.input.clone())
                    })
                    .context("Grid shortcut did not focus Find")?;
                cx.update_window(handle, |_, window, cx| {
                    input.update(cx, |input, cx| input.set_text("R003-C097", window, cx))
                })?;
                pump(&mut cx, |cx| {
                    view.read(cx).selection == Some(Selection::Cell(2, 96))
                })?;
                eprintln!("page find to column 97 {:?}", start.elapsed());
                capture(&mut cx, handle, output, "column97")?;
                press(&mut cx, handle, "escape")?;
                press(&mut cx, handle, "shift-left")?;
                ensure!(
                    view.read_with(&cx, |view, _| view
                        .selected_area()
                        .is_some_and(|area| area.columns == [95, 96])),
                    "Shift selection failed"
                );
                exercise_wide_grid(&mut cx, handle, &view, output)?;
            }
        }
    }
    let protected = Source {
        id: uuid::Uuid::new_v4(),
        production: true,
        read_only: true,
        name: "Archive".into(),
        ..source
    };
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.sources.push(Saved {
                source: protected.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connect(protected.clone(), String::new(), 0, window, cx);
        });
    })?;
    pump(&mut cx, |cx| {
        panel.read(cx).refresh.is_none() && panel.read(cx).session(&protected).is_ok()
    })?;
    cx.update_window(handle, |_, window, cx| {
        open(
            panel.clone(),
            protected.clone(),
            Operation::Browse {
                object: "orders".into(),
                offset: 0,
            },
            None,
            window,
            cx,
        )
    })?;
    cx.run_until_parked();
    let archive = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
        .context("protected console")?;
    pump(&mut cx, |cx| archive.read(cx).running.is_none())?;
    ensure!(archive.read_with(&cx, |view, _| view.source == protected
        && !view.can_edit()
        && view.page.is_some()));
    ensure!(
        workspace.read_with(&cx, |workspace, cx| workspace
            .items_of_type::<Console>(cx)
            .filter(|entry| entry.read(cx).object.as_deref() == Some("orders"))
            .count()
            == 2),
        "Same-named tables must not share a tab"
    );
    capture(&mut cx, handle, output, "protected")?;
    if env::var_os("LUMA_DB_METADATA").is_some() {
        use std::fmt::Write as _;
        let catalog_file = directory.path().join("catalog.sqlite");
        let mut schema = String::from("BEGIN;");
        for index in 0..10_000 {
            write!(
                schema,
                "CREATE VIEW catalog_{index:05} AS SELECT {index} AS marker;"
            )?;
        }
        schema.push_str("COMMIT;");
        ensure!(
            futures::executor::block_on(
                util::command::Command::new("sqlite3")
                    .arg(&catalog_file)
                    .arg(schema)
                    .status()
            )?
            .success()
        );
        let catalog = Source {
            id: uuid::Uuid::new_v4(),
            database: catalog_file.to_string_lossy().into_owned(),
            production: false,
            name: "Catalog".into(),
            ..protected
        };
        let start = Instant::now();
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.sources.push(Saved {
                    source: catalog.clone(),
                    credential: false,
                    group: String::new(),
                });
                panel.connect(catalog.clone(), String::new(), 0, window, cx);
            })
        })?;
        pump(&mut cx, |cx| {
            panel.read(cx).session(&catalog).is_ok() && panel.read(cx).refresh.is_none()
        })?;
        let search = panel
            .read_with(&cx, |panel, _| panel.search.clone())
            .context("Object search")?;
        eprintln!("10000 views · first catalog page {:?}", start.elapsed());
        let start = Instant::now();
        cx.update_window(handle, |_, window, cx| {
            search.update(cx, |search, cx| {
                search.input.focus_handle(cx).focus(window, cx);
                search
                    .input
                    .update(cx, |input, cx| input.set_text("catalog_09999", window, cx));
            })
        })?;
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(250));
        pump(&mut cx, |cx| search.read(cx).task.is_none())?;
        ensure!(
            search.read_with(&cx, |search, _| search.first_name()
                == Some("catalog_09999")),
            "Exact match was not first"
        );
        eprintln!(
            "10000 views · object lookup (virtual debounce) {:?}",
            start.elapsed()
        );
        capture(&mut cx, handle, output, "catalog-10000")?;
    }
    Ok(())
}

fn capture(
    cx: &mut HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    output: Option<&Path>,
    name: &str,
) -> Result<()> {
    // Keep the layout and event sequence identical when measuring without PNG encoding.
    match output {
        Some(directory) => visual::capture(cx, handle, directory, name),
        None => visual::present(cx, handle),
    }
}

fn exercise_wide_grid(
    cx: &mut HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    view: &Entity<Console>,
    output: Option<&Path>,
) -> Result<()> {
    use gpui::{MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput};
    let render = |cx: &mut HeadlessAppContext| -> Result<()> {
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        })?;
        cx.run_until_parked();
        Ok(())
    };
    let (horizontal, vertical, width) = cx.update_window(handle, |_, window, cx| {
        let console = view.read(cx);
        let grid = console.grid_columns.as_ref().context("missing grid")?;
        let state = console.interaction.read(cx);
        let horizontal = state.horizontal_scroll_handle.clone();
        let vertical = state.scroll_handle.0.borrow().base_handle.bounds();
        let width = grid
            .widths
            .read(cx)
            .widths()
            .get(1)
            .context("no columns")?
            .to_pixels(window.rem_size());
        anyhow::Ok((horizontal, vertical, width))
    })??;
    let (rows, columns) = view
        .read_with(&*cx, |view, _| {
            view.grid_columns
                .as_ref()
                .map(|columns| columns.rendered.get())
        })
        .context("viewport statistics")?;
    eprintln!("Last visible list batch: {rows} rows × {columns} data columns, out of 100 × 104.");
    ensure!(
        (1..100).contains(&rows) && (1..32).contains(&columns),
        "Expected horizontal and vertical windowing"
    );
    let frame = horizontal.bounds();
    ensure!(
        frame.size.width > width,
        "Incomplete horizontal viewport {frame:?}"
    );
    horizontal.set_offset(point(-width * 30., px(0.)));
    render(cx)?;
    let start = point(frame.left() + width * 0.5, vertical.top() + px(12.));
    let finish = point(frame.left() + width * 1.5, vertical.top() + px(60.));
    eprintln!("grid viewport {frame:?}, row area {vertical:?}, width {width:?}");
    crate::search::visual::click(
        cx,
        handle,
        f32::from(start.x),
        f32::from(start.y),
        MouseButton::Left,
    )?;
    cx.update_window(handle, |_, window, cx| {
        window.simulate_mouse_move(start, cx);
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
    })?;
    cx.run_until_parked();
    let anchor = view.read_with(&*cx, |view, _| view.selection);
    ensure!(
        anchor == Some(Selection::Cell(0, 30)),
        "Unexpected mouse target {anchor:?}"
    );
    let timer = Instant::now();
    let memory = resident_kib()?;
    for column in (30..=64).step_by(2) {
        horizontal.set_offset(point(-width * column as f32, px(0.)));
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: finish,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }),
                cx,
            );
        })?;
        render(cx)?;
    }
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                position: finish,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
            }),
            cx,
        );
    })?;
    cx.run_until_parked();
    eprintln!(
        "18 horizontal scroll and drag frames {:?}, RSS KiB {} to {}",
        timer.elapsed(),
        memory,
        resident_kib()?
    );
    let area = view
        .read_with(&*cx, |view, _| view.selected_area())
        .context("dragged area")?;
    ensure!(
        area.rows == (0..3),
        "Expected three selected rows, got {:?}",
        area.rows
    );
    ensure!(
        area.columns.first() == Some(&30) && area.columns.last() == Some(&65),
        "dragged columns {:?}",
        area.columns
    );
    press(cx, handle, "cmd-c")?;
    pump(cx, |cx| view.read(cx).copy_task.is_none())?;
    let clipboard = cx
        .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .context("clipboard")?;
    ensure!(
        clipboard.starts_with("R001-C031\t")
            && clipboard.contains("R001-C066")
            && clipboard.contains("R003-C066"),
        "missing copied values"
    );
    capture(cx, handle, output, "drag")?;
    // Resize the first fully visible data column after scrolling well past
    // the first viewport. Its physical edge must map back to logical column 65.
    let edge = point(frame.left() + width, vertical.top() + px(45.));
    let resized = point(edge.x + px(46.), edge.y);
    cx.update_window(handle, |_, window, cx| {
        window.simulate_mouse_move(edge, cx);
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                position: edge,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
    })?;
    render(cx)?;
    for position in [point(edge.x + px(12.), edge.y), resized] {
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }),
                cx,
            );
        })?;
        render(cx)?;
    }
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                position: resized,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
            }),
            cx,
        );
    })?;
    render(cx)?;
    let actual = cx.update_window(handle, |_, window, cx| {
        let grid = view.read(cx).grid_columns.as_ref().context("grid")?;
        let widths = grid.widths.read(cx).widths();
        let resized = widths
            .get(65)
            .context("column 65")?
            .to_pixels(window.rem_size());
        let next = widths
            .get(66)
            .context("column 66")?
            .to_pixels(window.rem_size());
        ensure!(
            resized > width + px(40.) && next == width,
            "Unexpected widths {resized:?} and {next:?}"
        );
        anyhow::Ok(resized)
    })??;
    ensure!(
        view.read_with(&*cx, |view, _| view.selected_area().is_some_and(
            |selection| selection.rows == area.rows && selection.columns == area.columns
        )),
        "Column resizing must not select an adjacent cell"
    );
    eprintln!("Resized column 65 from {width:?} to {actual:?}");
    capture(cx, handle, output, "resized")?;
    crate::search::visual::click(
        cx,
        handle,
        f32::from(finish.x),
        f32::from(finish.y + px(70.)),
        MouseButton::Right,
    )?;
    capture(cx, handle, output, "menu")?;
    press(cx, handle, "escape")?;
    Ok(())
}

fn resident_kib() -> Result<u64> {
    let output = futures::executor::block_on(
        util::command::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output(),
    )?;
    ensure!(output.status.success(), "cannot read test process RSS");
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}
