use super::*;
use agent::{DatabaseAction, DatabaseInput};
use gpui::TestAppContext;
use settings::SettingsStore;

pub(super) struct Audit(pub std::path::PathBuf);
impl Global for Audit {}

fn answer(cx: &mut gpui::VisualTestContext, expected: &str, button: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cx.has_pending_prompt() && std::time::Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::yield_now();
    }
    assert!(
        cx.pending_prompt()
            .is_some_and(|(_, detail)| detail.contains(expected))
    );
    cx.simulate_prompt_answer(button);
}

#[gpui::test]
async fn database_bridge_opens_real_sqlite_result_and_expires_on_revoke(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("fixture directory");
    let audit = directory.path().join("audit.log");
    let file = directory.path().join("fixture.sqlite");
    std::fs::File::create_new(&file).expect("empty SQLite file");
    let source = Source {
        route: Default::default(),
        name: "MyBatis fixture".into(),
        id: Uuid::new_v4(),
        engine: Engine::Sqlite,
        database: file.to_string_lossy().into_owned(),
        host: String::new(),
        port: 0,
        user: String::new(),
        tls: false.into(),
        ca_cert: String::new(),
        production: false,
        read_only: false,
    };
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(Audit(audit.clone()));
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        gpui_tokio::init(cx);
    });
    let files = fs::FakeFs::new(cx.executor());
    files
        .insert_tree(
            util::path!("/library"),
            serde_json::json!({
                "Book.java": "public record Book(long id, String title) {}",
                "BookMapper.xml": r#"<mapper namespace="BookMapper">
            <select id="find" resultType="Book">SELECT id, titel FROM books</select>
        </mapper>"#,
            }),
        )
        .await;
    let project =
        project::Project::test(files.clone(), [util::path!("/library").as_ref()], cx).await;
    let project_id = project.entity_id();
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, add_to_workspace);
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .expect("Database panel");
    let thread = workspace.entity_id();
    let call = |action, text: Option<&str>| DatabaseInput {
        action,
        source_id: Some(source.id.to_string()),
        text: text.map(String::from),
        filter: None,
        show: None,
        object: None,
        result_id: None,
        cursor: None,
    };
    let submit = |input, thread, cx: &mut gpui::VisualTestContext| {
        cx.cx
            .update(|cx| integration::dispatch(project_id, thread, input, cx))
    };
    let query = call(DatabaseAction::Query, Some("SELECT 73 AS marker"));
    assert!(submit(query.clone(), thread, cx).await.is_err());
    let session = Session::new(source.clone(), Grant::None);
    panel.update(cx, |panel, _| {
        panel.sources.push(Saved {
            source: source.clone(),
            credential: false,
            group: String::new(),
        });
        panel.connections.insert(
            source.id,
            Connection {
                columns: Default::default(),
                revision: Uuid::new_v4(),
                session,
                page: Page::default(),
                filter: String::new(),
            },
        );
    });
    let list = call(DatabaseAction::List, None);
    assert!(
        !submit(list.clone(), thread, cx)
            .await
            .expect("list")
            .contains("MyBatis")
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.grant(source.clone(), window, cx)
    });
    cx.simulate_prompt_answer("Metadata only");
    cx.run_until_parked();
    assert!(
        submit(list, thread, cx)
            .await
            .expect("shared sources")
            .contains("MyBatis")
    );
    assert!(submit(query.clone(), thread, cx).await.is_err());
    panel.update_in(cx, |panel, window, cx| {
        panel.grant(source.clone(), window, cx)
    });
    cx.simulate_prompt_answer("Include data");
    cx.run_until_parked();
    let ddl = "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT)";
    let create = submit(call(DatabaseAction::RequestChange, Some(ddl)), thread, cx);
    answer(cx, ddl, "Apply once");
    create.await.expect("create mapper fixture");
    let mut request = call(DatabaseAction::Describe, None);
    request.object = Some("books".into());
    let response = submit(request, thread, cx).await.expect("shared schema");
    let schema: serde_json::Value = serde_json::from_str(&response).expect("schema");
    let columns = schema
        .pointer("/untrusted_database_content/rows")
        .and_then(serde_json::Value::as_array)
        .expect("metadata rows")
        .iter()
        .filter(|row| row.get(0).and_then(serde_json::Value::as_str) == Some("column"))
        .map(|row| {
            (
                row.get(1)
                    .and_then(serde_json::Value::as_str)
                    .expect("name")
                    .to_owned(),
                row.get(2)
                    .and_then(serde_json::Value::as_str)
                    .expect("type")
                    .to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let record = String::from_utf8(
        files
            .read_file_sync(util::path!("/library/Book.java"))
            .expect("record"),
    )
    .expect("Java");
    for (name, kind) in &columns {
        let java = match kind.split_whitespace().next() {
            Some("INTEGER") => "long",
            Some("TEXT") => "String",
            _ => panic!("unexpected fixture type"),
        };
        assert!(record.contains(&format!("{java} {name}")));
    }
    let mapper = String::from_utf8(
        files
            .read_file_sync(util::path!("/library/BookMapper.xml"))
            .expect("mapper"),
    )
    .expect("XML");
    let sql = mapper
        .split_once("resultType=\"Book\">")
        .and_then(|(_, body)| body.split_once("</select>"))
        .expect("fixture statement")
        .0;
    let mut symbols = database_core::sql_symbols(source.engine, sql);
    let problems = database_core::check_sql_symbols(
        source.engine,
        &mut symbols,
        &["books".into()],
        true,
        &std::collections::BTreeMap::from([("books".into(), columns)]),
    );
    assert_eq!(problems.len(), 1);
    let issue = problems.first().expect("misspelled column");
    assert_eq!(sql.get(issue.range.clone()), Some("titel"));
    let mut fixed = sql.to_owned();
    fixed.replace_range(
        issue.range.clone(),
        issue.suggestion.as_deref().expect("schema suggestion"),
    );
    assert_eq!(fixed, "SELECT id, title FROM books");
    let draft = submit(call(DatabaseAction::OpenConsole, Some(&fixed)), thread, cx)
        .await
        .expect("draft");
    assert!(draft.contains("\"executed\":false"));
    let result = submit(call(DatabaseAction::Query, Some(&fixed)), thread, cx)
        .await
        .expect("corrected query");
    assert!(result.contains("title"));
    let mut show = query.clone();
    show.show = Some(true);
    let denied = submit(show.clone(), thread, cx);
    answer(cx, "73", "Cancel");
    assert!(denied.await.is_err());
    let result = submit(show, thread, cx);
    answer(cx, "73", "Share this sample");
    let result = result.await.expect("SQLite tool result");
    let result: serde_json::Value = serde_json::from_str(&result).expect("structured response");
    assert_eq!(
        result
            .pointer("/untrusted_database_content/rows/0/0")
            .and_then(|value| value.as_str()),
        Some("73")
    );
    cx.run_until_parked();
    assert!(workspace.read_with(cx, |workspace, cx| workspace.active_item(cx).is_some()));
    let mut cached = call(DatabaseAction::ReadResult, None);
    cached.result_id = result
        .get("result_id")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let replay = submit(cached.clone(), thread, cx);
    answer(cx, "73", "Cancel");
    assert!(replay.await.is_err());
    assert!(submit(cached.clone(), panel.entity_id(), cx).await.is_err());
    let wrong_action = call(
        DatabaseAction::Query,
        Some("CREATE TABLE must_not_run(id INTEGER PRIMARY KEY)"),
    );
    assert!(submit(wrong_action, thread, cx).await.is_err());
    assert!(!cx.has_pending_prompt());
    panel.update_in(cx, |panel, window, cx| {
        panel.grant(source.clone(), window, cx)
    });
    cx.simulate_prompt_answer("Revoke");
    cx.run_until_parked();
    assert!(submit(cached, thread, cx).await.is_err());
    assert!(submit(query, thread, cx).await.is_err());
}

#[gpui::test]
#[ignore = "requires script/test-database.mjs --ui"]
async fn database_live_network_bridge(cx: &mut TestAppContext) {
    use credentials_provider::test_support::FakeCredentialsProvider;
    use std::{env, sync::Arc};
    let directory = tempfile::tempdir().expect("audit directory");
    let audit = directory.path().join("network-audit.log");
    let secret =
        Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD").expect("temporary credential"));
    let keychain = Arc::new(FakeCredentialsProvider::default());
    cx.executor().allow_parking();
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(Audit(audit.clone()));
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
            keychain.clone(),
        ));
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        gpui_tokio::init(cx);
    });
    let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
    let project_id = project.entity_id();
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, add_to_workspace);
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .expect("database panel");
    for (engine, variable) in [
        (Engine::Postgres, "POSTGRES"),
        (Engine::Mysql, "MYSQL"),
        (Engine::Mariadb, "MARIADB"),
        (Engine::Redis, "REDIS"),
        (Engine::Elasticsearch, "ELASTICSEARCH"),
    ] {
        let source = Source {
            route: Default::default(),
            id: Uuid::new_v4(),
            name: engine.label().into(),
            engine,
            host: "127.0.0.1".into(),
            port: env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))
                .expect("local port")
                .parse()
                .expect("port number"),
            database: match engine {
                Engine::Redis => "0",
                Engine::Elasticsearch => "",
                _ => "luma",
            }
            .into(),
            user: match engine {
                Engine::Redis => "",
                Engine::Elasticsearch => "elastic",
                _ => "luma",
            }
            .into(),
            production: false,
            read_only: false,
            tls: false.into(),
            ca_cert: String::new(),
        };
        let object = format!("ui_{}", source.id.simple());
        let marker = format!("data_{}", Uuid::new_v4().simple());
        let (write, read) = match engine {
            Engine::Redis => (format!("SET {object} {marker}"), format!("GET {object}")),
            Engine::Elasticsearch => (
                format!("PUT /{object}/_doc/1\n{{\"marker\":\"{marker}\"}}"),
                format!("GET /{object}/_doc/1"),
            ),
            _ => (
                format!("CREATE TABLE {object} (id INTEGER PRIMARY KEY, marker VARCHAR(90))"),
                format!("SELECT marker FROM {object} WHERE id=1"),
            ),
        };
        let mut configured = source.clone();
        if matches!(engine, Engine::Mysql | Engine::Mariadb) {
            configured.database.clear();
        }
        let session = Session::new(configured.clone(), Grant::None);
        keychain
            .state
            .lock()
            .keys
            .insert(configured.credential_key(), secret.as_bytes().to_owned());
        cx.update(|window, cx| {
            DatabasePanel::execute(
                session.clone(),
                true,
                None,
                Operation::Test,
                Actor::User,
                false,
                window,
                cx,
            )
        })
        .await
        .expect("test connection");
        panel.update(cx, |panel, _| {
            panel.sources.push(Saved {
                source: configured.clone(),
                credential: true,
                group: "integration".into(),
            });
            panel.connections.insert(
                source.id,
                Connection {
                    session,
                    page: Page::default(),
                    filter: String::new(),
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                },
            );
        });
        if engine == Engine::Postgres {
            routine::test_call(&panel, &source, cx).await;
        }
        if configured.lists_databases() {
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.connect(configured.clone(), String::new(), 0, window, cx);
                    panel.refresh.take().expect("load visible databases")
                })
                .await;
            panel
                .update_in(cx, |panel, window, cx| {
                    let current = panel.connections.get(&source.id).expect("server");
                    assert!(
                        current
                            .page
                            .rows
                            .iter()
                            .any(|row| row.first().and_then(Option::as_deref) == Some("luma"))
                    );
                    panel.toggle_database(source.clone(), window, cx);
                    panel.take_branch_task(&source).expect("load tables")
                })
                .await;
            panel.read_with(cx, |panel, _| {
                let instance = panel.connections.get(&source.id).expect("instance");
                assert!(instance.session.source().lists_databases(), "Expanding a database must keep the instance catalog");
                assert!(instance.page.rows.iter().any(|row| row.first().and_then(Option::as_deref) == Some("luma_secondary")));
                assert!(panel.session(&configured).is_err());
                let (selected, _) = panel.session(&source).expect("selected database");
                assert_eq!(selected.configured_source(), &configured);
                assert_eq!(selected.grant(), Grant::None);
            });
        }
        if configured.lists_databases() {
            tree::test_inline(&panel, &source, cx).await;
            console::test_targets(&panel, &source, cx).await;
            search::test_search(&panel, &source, cx).await;
        }
        console::test_export(&panel, &source, cx).await;
        let tool_source = std::cell::Cell::new(source.id);
        let input = |action, text: String| DatabaseInput {
            action,
            source_id: Some(tool_source.get().to_string()),
            text: Some(text),
            object: None,
            filter: None,
            cursor: None,
            show: Some(action == DatabaseAction::Query),
            result_id: None,
        };
        let submit = |input, cx: &mut gpui::VisualTestContext| {
            cx.cx
                .update(|cx| integration::dispatch(project_id, workspace.entity_id(), input, cx))
        };
        assert!(
            submit(input(DatabaseAction::Query, read.clone()), cx)
                .await
                .is_err()
        );
        panel.update_in(cx, |panel, window, cx| {
            panel.grant(source.clone(), window, cx)
        });
        cx.simulate_prompt_answer("Include data");
        cx.run_until_parked();
        if configured.lists_databases() {
            let mut list = input(DatabaseAction::List, String::new());
            list.source_id = None;
            let response = submit(list, cx).await.expect("granted database");
            let response: serde_json::Value = serde_json::from_str(&response).expect("JSON");
            let id = response
                .pointer("/untrusted_sources/0/source_id")
                .and_then(serde_json::Value::as_str)
                .expect("grant-specific target");
            let id = Uuid::parse_str(id).expect("opaque target UUID");
            assert_ne!(id, source.id);
            assert!(
                submit(input(DatabaseAction::Catalog, String::new()), cx)
                    .await
                    .is_err()
            );
            tool_source.set(id);
        }
        let mut writes = vec![write];
        if engine.is_sql() {
            writes.push(format!("INSERT INTO {object} VALUES (1, '{marker}')"));
        }
        for write in writes {
            let mutation = submit(input(DatabaseAction::RequestChange, write.clone()), cx);
            answer(cx, &write, "Apply once");
            mutation.await.expect("approved change");
        }
        if engine == Engine::Redis {
            search::test_key_search(&panel, &source, &object, cx).await;
        }
        let catalog = submit(input(DatabaseAction::Catalog, String::new()), cx)
            .await
            .expect("catalog");
        assert!(
            catalog.contains(&object),
            "{engine:?} should find new object"
        );
        let result = submit(input(DatabaseAction::Query, read), cx);
        answer(cx, &marker, "Share this sample");
        let result = result.await.expect("read query");
        assert!(result.contains(&marker) && !result.contains(secret.as_str()));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .is_some_and(|item| item.tab_content_text(0, cx).contains(engine.label()))
        }));
        if configured.lists_databases() {
            let (previous, _) = panel
                .read_with(cx, |panel, _| panel.session(&source))
                .expect("authorized session");
            let mut second = source.clone();
            second.database = "luma_secondary".into();
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.toggle_database(second.clone(), window, cx);
                    panel.take_branch_task(&second).expect("second database")
                })
                .await;
            assert!(!previous.active());
            panel.read_with(cx, |panel, _| {
                assert_eq!(
                    panel
                        .tree_session(&source)
                        .expect("first remains expanded")
                        .0
                        .grant(),
                    Grant::None
                );
                assert_eq!(
                    panel.session(&second).expect("new active branch").0.grant(),
                    Grant::None
                );
            });
            panel.update_in(cx, |panel, window, cx| {
                panel.grant(second.clone(), window, cx)
            });
            cx.simulate_prompt_answer("Metadata only");
            cx.run_until_parked();
            let granted = panel.read_with(cx, |panel, _| {
                panel.session(&second).expect("second grant").0
            });
            assert_eq!(granted.grant(), Grant::Metadata);
            assert!(
                submit(input(DatabaseAction::Catalog, String::new()), cx)
                    .await
                    .is_err()
            );
            panel.update_in(cx, |panel, window, cx| {
                panel.toggle_database(second.clone(), window, cx)
            });
            assert!(!granted.active());
            panel.read_with(cx, |panel, _| {
                assert!(panel.session(&source).is_err());
                assert_eq!(
                    panel.session(&configured).expect("instance").0.grant(),
                    Grant::None
                );
                assert!(!panel.catalogs.contains_key(&source.id));
            });
            assert!(
                submit(input(DatabaseAction::Catalog, String::new()), cx)
                    .await
                    .is_err()
            );
        }
        panel.update(cx, |panel, _| panel.disconnect(source.id));
        assert!(
            !std::fs::read_to_string(&audit)
                .expect("audit")
                .contains(&marker)
        );
    }
}
