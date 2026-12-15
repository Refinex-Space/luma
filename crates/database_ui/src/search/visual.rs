use super::*;
use assets::Assets;
use credentials_provider::test_support::FakeCredentialsProvider;
use gpui::{
    HeadlessAppContext, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput, point, size,
};
use std::{env, path::PathBuf, sync::Arc, time::Instant};

#[test]
#[ignore = "requires macOS Metal and the fixtures from script/test-database.mjs --visual"]
fn database_search_visual() -> Result<()> {
    let output = PathBuf::from(env::var("VISUAL_TEST_OUTPUT_DIR")?);
    std::fs::create_dir_all(&output)?;
    let directory = tempfile::tempdir()?;
    let credentials = Arc::new(FakeCredentialsProvider::default());
    let secret = Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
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
    let (app, project) = cx.update(|cx| {
        Assets.load_fonts(cx)?;
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(crate::tests::Audit(directory.path().join("audit.log")));
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
            credentials.clone(),
        ));
        let app = workspace::AppState::test(cx);
        gpui_tokio::init(cx);
        editor::init(cx);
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
        anyhow::Ok((app, project))
    })?;
    let window = cx.open_window(size(px(960.), px(640.)), |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
        cx.new(|cx| workspace::MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.update(&mut cx, |multi, window, cx| {
        let workspace = multi.workspace().clone();
        workspace.update(cx, |workspace, cx| {
            crate::add_to_workspace(workspace, window, cx)
        });
        workspace
    })?;
    cx.run_until_parked();
    let panel = workspace
        .read_with(&cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .context("Missing database panel")?;
    for (engine, variable, label, database, scenarios) in [
        (
            Engine::Mysql,
            "MYSQL",
            "Commerce",
            "luma",
            vec![
                ("luma_secondary.orders", false, "mysql-qualified"),
                ("orders_missing", false, "mysql-empty"),
                ("order", false, "mysql-objects"),
            ],
        ),
        (
            Engine::Redis,
            "REDIS",
            "Cache",
            "0",
            vec![
                ("store:customer:*", false, "redis-glob"),
                ("[invalid", true, "redis-error"),
                (r"^store:customer:\d+$", true, "redis-regex"),
            ],
        ),
    ] {
        let source = Source {
            id: Uuid::new_v4(),
            name: label.into(),
            engine,
            host: "127.0.0.1".into(),
            port: env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))?.parse()?,
            user: if engine == Engine::Mysql {
                "luma".into()
            } else {
                String::new()
            },
            database: database.into(),
            tls: false.into(),
            route: Default::default(),
            production: false,
            read_only: false,
            ca_cert: String::new(),
        };
        credentials
            .state
            .lock()
            .keys
            .insert(source.credential_key(), secret.as_bytes().to_vec());
        cx.update_window(window.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<DatabasePanel>(window, cx)
            });
            panel.update(cx, |state, cx| {
                state.sources.push(Saved {
                    source: source.clone(),
                    credential: true,
                    group: String::new(),
                });
                state.connect(source.clone(), String::new(), 0, window, cx);
            });
        })?;
        pump(&mut cx, |cx| {
            let state = panel.read(cx);
            state.refresh.is_none() && state.session(&source).is_ok()
        })?;
        cx.update_window(window.into(), |_, window, cx| {
            panel.read(cx).session(&source)?;
            open(panel.clone(), &source, window, cx);
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
        let view = workspace
            .read_with(&cx, |workspace, cx| workspace.active_modal::<Search>(cx))
            .context("Missing search dialog")?;
        for (pattern, regex, file) in scenarios {
            if regex != view.read_with(&cx, |search, _| search.regex) {
                click(&mut cx, window.into(), 748., 119., MouseButton::Left)?;
                ensure!(
                    view.read_with(&cx, |search, _| search.regex) == regex,
                    "Regex toggle did not switch modes"
                );
            }
            cx.update_window(window.into(), |_, window, cx| {
                view.update(cx, |search, cx| {
                    search
                        .input
                        .update(cx, |input, cx| input.set_text(pattern, window, cx));
                });
            })?;
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(220));
            pump(&mut cx, |cx| view.read(cx).task.is_none())?;
            let target = view.read_with(&cx, |search, _| {
                let mut target = 0;
                ensure!(search.query == pattern, "Search input did not change");
                match file {
                    "mysql-objects" => {
                        for kind in ["TABLE", "FUNCTION", "PROCEDURE", "VIEW"] {
                            ensure!(
                                search.hits.iter().any(|hit| hit.kind == kind),
                                "Missing object kind {kind}"
                            );
                        }
                        ensure!(
                            search
                                .hits
                                .iter()
                                .filter(|hit| hit.name == "orders")
                                .count()
                                == 2,
                            "Missing same-name result"
                        );
                        target = search
                            .hits
                            .iter()
                            .position(|hit| {
                                hit.database.as_deref() == Some("luma_secondary")
                                    && hit.name == "orders"
                            })
                            .context("Missing secondary table")?;
                    }
                    "mysql-qualified" => ensure!(
                        search.hits.len() == 1
                            && search.hits.first().is_some_and(
                                |hit| hit.database.as_deref() == Some("luma_secondary")
                            ),
                        "Incorrect qualified result"
                    ),
                    "mysql-empty" => ensure!(
                        search.error.is_none() && search.hits.is_empty(),
                        "Unexpected object"
                    ),
                    "redis-glob" => ensure!(search.hits.len() == 3, "Missing glob result"),
                    "redis-regex" => {
                        ensure!(search.hits.len() == 2, "Missing regex result");
                        target = search
                            .hits
                            .iter()
                            .position(|hit| hit.name == "store:customer:42")
                            .context("Missing hash key")?;
                    }
                    "redis-error" => ensure!(
                        search.error.is_some() && search.hits.is_empty(),
                        "Missing pattern error"
                    ),
                    _ => anyhow::bail!("Unknown scenario"),
                }
                anyhow::Ok(target)
            })?;
            for _ in 0..target {
                press(&mut cx, window.into(), "down")?;
            }
            ensure!(
                view.read_with(&cx, |search, _| search.selected) == target,
                "Keyboard selection did not reach the requested row"
            );
            capture(&mut cx, window.into(), &output, file)?;
        }
        press(&mut cx, window.into(), "enter")?;
        let expected = if engine == Engine::Mysql {
            "Shanghai"
        } else {
            "Chengdu"
        };
        pump(&mut cx, |cx| {
            console::visual_result(&workspace, expected, cx)
        })?;
        capture(
            &mut cx,
            window.into(),
            &output,
            if engine == Engine::Mysql {
                "mysql-opened"
            } else {
                "redis-opened"
            },
        )?;
        if engine == Engine::Mysql {
            // The test viewport is fixed at 960 x 640 logical pixels.
            for (x, y, button, name) in [
                (945., 190., MouseButton::Left, "export-menu"),
                (489., 245., MouseButton::Right, "result-menu"),
            ] {
                click(&mut cx, window.into(), x, y, button)?;
                capture(&mut cx, window.into(), &output, name)?;
                click(&mut cx, window.into(), 406., 307., MouseButton::Left)?;
            }
            let mut secondary = source.clone();
            secondary.database = "luma_secondary".into();
            click(&mut cx, window.into(), 129., 322., MouseButton::Left)?;
            pump(&mut cx, |cx| panel.read(cx).session(&secondary).is_ok())?;
            capture(&mut cx, window.into(), &output, "databases")?;
            let column_key =
                |source: &Source| (source.id, source.database.clone(), "orders".to_owned());
            for (target, y) in [(&secondary, 371.), (&source, 249.)] {
                click(&mut cx, window.into(), 84., y, MouseButton::Left)?;
                pump(&mut cx, |cx| {
                    matches!(
                        panel.read(cx).expanded.get(&column_key(target)),
                        Some(tree::Columns::Ready(_))
                    )
                })?;
            }
            panel.read_with(&cx, |state, _| {
                for (target, field) in [(&secondary, "region"), (&source, "total")] {
                    let Some(tree::Columns::Ready(columns)) =
                        state.expanded.get(&column_key(target))
                    else {
                        anyhow::bail!("Columns collapsed")
                    };
                    ensure!(
                        columns.iter().any(|(name, _)| name == field),
                        "Incorrect column in the tree"
                    );
                }
                anyhow::Ok(())
            })?;
            capture(&mut cx, window.into(), &output, "database-columns")?;
            click(&mut cx, window.into(), 108., 150., MouseButton::Right)?;
            capture(&mut cx, window.into(), &output, "database-menu")?;
            click(&mut cx, window.into(), 164., 163., MouseButton::Left)?;
            pump(&mut cx, |cx| {
                workspace
                    .read(cx)
                    .active_item(cx)
                    .is_some_and(|item| item.tab_content_text(0, cx).contains(" / luma · "))
            })?;
            ensure!(
                panel.read_with(&cx, |state, _| state.session(&secondary).is_ok()),
                "New query changed the active branch"
            );
            capture(&mut cx, window.into(), &output, "database-query")?;
            click(&mut cx, window.into(), 56., 150., MouseButton::Left)?;
            panel.read_with(&cx, |state, _| {
                ensure!(
                    state.database_branch(&source).is_none()
                        && state.expanded.contains_key(&column_key(&secondary)),
                    "Collapsing one database changed another branch"
                );
                anyhow::Ok(())
            })?;
            capture(&mut cx, window.into(), &output, "database-collapsed")?;
            click(&mut cx, window.into(), 322., 199., MouseButton::Left)?;
            cx.update_window(window.into(), |_, window, cx| {
                let filter = panel
                    .read(cx)
                    .database_branch(&secondary)
                    .and_then(|branch| branch.filter_editor())
                    .context("Filter did not open")?;
                filter.update(cx, |editor, cx| editor.set_text("orders", window, cx));
                anyhow::Ok(())
            })??;
            capture(&mut cx, window.into(), &output, "database-filter-input")?;
            press(&mut cx, window.into(), "enter")?;
            pump(&mut cx, |cx| {
                panel
                    .read(cx)
                    .tree_connection(&secondary)
                    .is_some_and(|connection| {
                        connection.filter == "orders" && connection.page.rows.len() == 1
                    })
            })?;
            capture(&mut cx, window.into(), &output, "database-filtered")?;
            let filter = panel
                .read_with(&cx, |state, _| {
                    state
                        .database_branch(&secondary)
                        .and_then(|branch| branch.filter_editor())
                })
                .context("Missing table filter")?;
            ensure!(
                filter.read_with(&cx, |editor, _| editor
                    .last_bounds()
                    .is_some_and(|bounds| bounds.size.width > px(140.))),
                "The table filter collapsed to its padding"
            );

            click(&mut cx, window.into(), 322., 199., MouseButton::Left)?;
            pump(&mut cx, |cx| {
                panel
                    .read(cx)
                    .tree_connection(&secondary)
                    .is_some_and(|connection| {
                        connection.filter.is_empty() && connection.page.rows.len() == 2
                    })
            })?;
            click(&mut cx, window.into(), 108., 150., MouseButton::Left)?;
            pump(&mut cx, |cx| panel.read(cx).session(&source).is_ok())?;
            cx.update_window(window.into(), |_, window, cx| {
                table_design::open(
                    panel.clone(),
                    source.clone(),
                    "orders".into(),
                    None,
                    window,
                    cx,
                )
            })?;
            for (foreign, name) in [(false, "column-type"), (true, "foreign-key")] {
                let deadline = Instant::now() + Duration::from_secs(12);
                loop {
                    cx.run_until_parked();
                    if cx.update_window(window.into(), |_, window, cx| {
                        table_design::visual_form(&workspace, foreign, window, cx)
                    })? {
                        break;
                    }
                    ensure!(Instant::now() < deadline, "Designer did not load");
                    std::thread::yield_now();
                }
                capture(&mut cx, window.into(), &output, name)?;
            }
        }
    }
    let source = panel
        .read_with(&cx, |panel, _| {
            panel
                .sources
                .iter()
                .find(|saved| saved.source.engine == Engine::Mysql)
                .map(|saved| saved.source.clone())
        })
        .context("Missing fixture")?;
    cx.update_window(window.into(), |_, window, cx| {
        routine::open(
            panel,
            source,
            "adjust_order".into(),
            "PROCEDURE".into(),
            window,
            cx,
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        cx.run_until_parked();
        if cx.update_window(window.into(), |_, window, cx| {
            routine::visual_form(&workspace, window, cx)
        })? {
            break;
        }
        ensure!(Instant::now() < deadline, "Routine did not load");
        std::thread::yield_now();
    }
    capture(&mut cx, window.into(), &output, "routine")?;
    Ok(())
}

fn press(
    cx: &mut HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    key: &'static str,
) -> Result<()> {
    let keystroke = gpui::Keystroke::parse(key)?;
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke,
                is_held: false,
                prefer_character_input: false,
            }),
            cx,
        );
    })?;
    cx.run_until_parked();
    Ok(())
}

fn click(
    cx: &mut HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    x: f32,
    y: f32,
    button: MouseButton,
) -> Result<()> {
    cx.update_window(handle, |_, window, cx| {
        let position = point(px(x), px(y));
        window.simulate_mouse_move(position, cx);
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                position,
                button,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                position,
                button,
                modifiers: Default::default(),
                click_count: 1,
            }),
            cx,
        );
    })?;
    cx.run_until_parked();
    Ok(())
}

fn capture(
    cx: &mut HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    output: &std::path::Path,
    file: &str,
) -> Result<()> {
    for _ in 0..3 {
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        })?;
        cx.run_until_parked();
    }
    cx.capture_screenshot(window)?
        .save(output.join(format!("{file}.png")))?;
    Ok(())
}

fn pump(cx: &mut HeadlessAppContext, ready: impl Fn(&App) -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(18);
    loop {
        cx.run_until_parked();
        if cx.update(|cx| ready(cx)) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Database rendering timed out");
        std::thread::yield_now();
    }
}
