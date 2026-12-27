use super::*;
use agent_ui::resources::{Group, Target};
use gpui::{Global, TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use settings::SettingsStore;

pub(super) struct Audit(pub std::path::PathBuf);
impl Global for Audit {}

pub(super) fn wait_for_prompt(cx: &mut gpui::VisualTestContext, expected: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cx.has_pending_prompt() && std::time::Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::yield_now();
    }
    assert!(
        cx.pending_prompt()
            .is_some_and(|(_, detail)| detail.contains(expected))
    );
}

fn answer(cx: &mut VisualTestContext, expected: &str, button: &str) {
    wait_for_prompt(cx, expected);
    cx.simulate_prompt_answer(button);
}

pub(super) fn test_target(panel: &Entity<DatabasePanel>, cx: &mut VisualTestContext) -> Target {
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    cx.cx.update(|cx| {
        Target::for_test_workspace(&project, workspace.entity_id(), workspace.entity_id(), cx)
    })
}

fn access(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    target: &Target,
    answer: &str,
    cx: &mut VisualTestContext,
) -> Option<Uuid> {
    panel.update_in(cx, |panel, window, cx| {
        panel.review_access(source.clone(), target.clone(), window, cx)
    });
    assert!(cx.pending_prompt().is_some_and(
        |(_, detail)| detail.contains(&source.name) && detail.contains(&target.recipient())
    ));
    cx.simulate_prompt_answer(answer);
    cx.run_until_parked();
    panel.read_with(cx, |panel, _| {
        panel
            .share_for(source, target.thread_id())
            .map(integration::Share::reference)
    })
}

fn submit(
    target: &Target,
    reference: Uuid,
    action: &str,
    args: Value,
    cx: &mut VisualTestContext,
) -> Task<Result<Value>> {
    cx.cx
        .update(|cx| target.dispatch_test(Group::Database, reference, action, args, cx))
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
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, add_to_workspace);
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .expect("Database panel");
    let target = test_target(&panel, cx);
    let other = cx.cx.update(|cx| {
        let project = workspace.read(cx).project().clone();
        Target::for_test_workspace(&project, panel.entity_id(), workspace.entity_id(), cx)
    });
    let query = json!({"text": "SELECT 73 AS marker"});
    assert!(
        submit(&target, source.id, "query", query.clone(), cx)
            .await
            .is_err()
    );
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
                session: session.clone(),
                page: Page::default(),
                filter: String::new(),
            },
        );
    });
    let list = submit(&target, Uuid::nil(), "list", json!({}), cx)
        .await
        .expect("no shares");
    assert_eq!(list["resources"], json!([]));
    let metadata = access(&panel, &source, &target, "Metadata only", cx).expect("metadata");
    let list = submit(&target, Uuid::nil(), "list", json!({}), cx)
        .await
        .expect("metadata list");
    assert_eq!(list["resources"][0]["reference"], metadata.to_string());
    assert!(
        list["resources"][0]["access"]
            .as_str()
            .is_some_and(|level| level.contains(t("Metadata only")))
    );
    for forbidden in [
        &source.name,
        &source.database,
        &source.id.to_string(),
        &session.id.to_string(),
    ] {
        assert!(!list.to_string().contains(forbidden));
    }
    assert!(
        submit(&target, metadata, "catalog", json!({}), cx)
            .await
            .is_ok()
    );
    for (action, arguments) in [
        ("query", query.clone()),
        ("browse", json!({"object":"books"})),
        (
            "request_change",
            json!({"text":"CREATE TABLE forbidden(x INT)"}),
        ),
    ] {
        assert_eq!(
            submit(&target, metadata, action, arguments, cx)
                .await
                .expect_err("metadata cannot authorize data access")
                .to_string(),
            "restricted"
        );
    }
    assert!(
        submit(
            &target,
            metadata,
            "catalog",
            json!({"source_id":source.id}),
            cx
        )
        .await
        .is_err()
    );
    assert!(!cx.has_pending_prompt());
    let reference = access(&panel, &source, &target, "Include data", cx).expect("data");
    assert_ne!(metadata, reference);
    assert!(
        submit(&target, metadata, "catalog", json!({}), cx)
            .await
            .is_err()
    );
    let other_list = submit(&other, Uuid::nil(), "list", json!({}), cx)
        .await
        .expect("other list");
    assert_eq!(other_list["resources"], json!([]));
    assert!(
        submit(&other, reference, "query", query.clone(), cx)
            .await
            .is_err()
    );
    let ddl = "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT)";
    let create = submit(
        &target,
        reference,
        "request_change",
        json!({"text":ddl}),
        cx,
    );
    answer(cx, ddl, "Apply once");
    create.await.expect("create mapper fixture");
    let schema = submit(
        &target,
        reference,
        "describe",
        json!({"object":"books"}),
        cx,
    )
    .await
    .expect("shared schema");
    assert!(schema.get("source_id").is_none() && schema.get("session_id").is_none());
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
    let draft = submit(
        &target,
        reference,
        "open_console",
        json!({"text":fixed}),
        cx,
    )
    .await
    .expect("draft");
    assert_eq!(draft["executed"], false);
    let result = submit(&target, reference, "query", json!({"text":fixed}), cx)
        .await
        .expect("corrected query");
    assert!(result.to_string().contains("title"));
    let show = json!({"text":"SELECT 73 AS marker", "show":true});
    let denied = submit(&target, reference, "query", show.clone(), cx);
    answer(cx, "73", "Cancel");
    assert_eq!(
        denied.await.expect_err("sample rejected").to_string(),
        "denied"
    );
    let result = submit(&target, reference, "query", show, cx);
    answer(cx, "73", "Share this sample");
    let result = result.await.expect("SQLite tool result");
    assert_eq!(result["untrusted_database_content"]["rows"][0][0], "73");
    cx.run_until_parked();
    assert!(workspace.read_with(cx, console::viewing_shared_result));
    let cached = json!({"result_id":result["result_id"]});
    let replay = submit(&target, reference, "read_result", cached.clone(), cx);
    answer(cx, "73", "Cancel");
    assert_eq!(replay.await.expect_err("rejected").to_string(), "denied");
    let other_access =
        access(&panel, &source, &other, "Include data", cx).expect("independent share");
    assert_ne!(other_access, reference);
    assert!(
        submit(&other, reference, "read_result", cached.clone(), cx)
            .await
            .is_err()
    );
    assert!(
        submit(&other, other_access, "read_result", cached.clone(), cx)
            .await
            .is_err()
    );
    assert!(
        submit(
            &target,
            reference,
            "query",
            json!({"text":"CREATE TABLE must_not_run(id INTEGER PRIMARY KEY)"}),
            cx
        )
        .await
        .is_err()
    );
    assert!(!cx.has_pending_prompt());

    let first = "INSERT INTO books VALUES (1, 'first')";
    let approved = submit(
        &target,
        reference,
        "request_change",
        json!({"text":first}),
        cx,
    );
    answer(cx, first, "Apply once");
    assert_eq!(approved.await.expect("one approval")["affected"], 1);
    let changed = "INSERT INTO books VALUES (2, 'changed')";
    let rejected = submit(
        &target,
        reference,
        "request_change",
        json!({"text":changed}),
        cx,
    );
    answer(cx, changed, "Cancel");
    assert_eq!(
        rejected
            .await
            .expect_err("changed SQL needs fresh approval")
            .to_string(),
        "denied"
    );
    let sample = submit(&target, reference, "browse", json!({"object":"books"}), cx);
    answer(cx, "first", "Share this sample");
    let first_page = sample.await.expect("one row");
    assert_eq!(
        first_page["untrusted_database_content"]["rows"],
        json!([["1", "first"]])
    );
    let approved = submit(
        &target,
        reference,
        "request_change",
        json!({"text":changed}),
        cx,
    );
    answer(cx, changed, "Apply once");
    assert_eq!(approved.await.expect("new approval")["affected"], 1);
    let values = (3..=26)
        .map(|number| format!("({number}, 'other')"))
        .collect::<Vec<_>>()
        .join(", ");
    let insert = format!("INSERT INTO books VALUES {values}");
    let approved = submit(
        &target,
        reference,
        "request_change",
        json!({"text":insert}),
        cx,
    );
    answer(cx, &insert, "Apply once");
    approved.await.expect("page fixture");
    let sample = submit(&target, reference, "browse", json!({"object":"books"}), cx);
    answer(cx, "first", "Share this sample");
    let first_page = sample.await.expect("first page");
    assert_eq!(first_page["result_cursor"], 20);
    let page_args =
        json!({"cursor":first_page["result_cursor"], "result_id":first_page["result_id"]});
    let sample = submit(&target, reference, "read_result", page_args.clone(), cx);
    answer(cx, "21", "Share this sample");
    let next = sample.await.expect("next page");
    assert_eq!(next["untrusted_database_content"]["rows"][0][0], "21");
    assert_eq!(next["result_cursor"], Value::Null);
    assert!(
        submit(&other, other_access, "read_result", page_args.clone(), cx)
            .await
            .is_err()
    );

    assert_eq!(access(&panel, &source, &target, "Revoke", cx), None);
    assert!(session.active());
    assert_eq!(session.grant(), Grant::None);
    assert!(
        submit(&target, reference, "read_result", cached, cx)
            .await
            .is_err()
    );
    assert!(
        submit(&target, reference, "query", query.clone(), cx)
            .await
            .is_err()
    );
    assert!(
        submit(&other, other_access, "catalog", json!({}), cx)
            .await
            .is_ok()
    );
    let renewed = access(&panel, &source, &target, "Include data", cx).expect("fresh share");
    assert_ne!(renewed, reference);
    assert!(
        submit(&target, renewed, "read_result", page_args, cx)
            .await
            .is_err()
    );

    let pending = submit(
        &target,
        renewed,
        "request_change",
        json!({"text":"DELETE FROM books WHERE id=1"}),
        cx,
    );
    wait_for_prompt(cx, "DELETE FROM books WHERE id=1");
    panel.update(cx, |panel, _| panel.disconnect(source.id));
    cx.simulate_prompt_answer("Apply once");
    assert!(pending.await.is_err());
    assert!(!session.active());
    assert!(
        submit(&other, other_access, "catalog", json!({}), cx)
            .await
            .is_err()
    );
    let verify = cx
        .update(|window, cx| {
            DatabasePanel::execute(
                Session::new(source.clone(), Grant::None),
                false,
                None,
                Operation::Query("SELECT count(*) FROM books".into()),
                Actor::User,
                false,
                window,
                cx,
            )
        })
        .await
        .expect("IDE still usable");
    assert_eq!(verify.rows, vec![vec![Some("26".into())]]);
    let audit = std::fs::read_to_string(&audit).expect("audit");
    assert!(!audit.contains("books") && !audit.contains("marker") && audit.contains("declined"));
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
        let target = test_target(&panel, cx);
        assert!(
            submit(&target, source.id, "query", json!({"text":read}), cx)
                .await
                .is_err()
        );
        let reference = access(&panel, &source, &target, "Include data", cx).expect("data access");
        let list = submit(&target, Uuid::nil(), "list", json!({}), cx)
            .await
            .expect("list");
        assert_eq!(list["resources"][0]["reference"], reference.to_string());
        assert_ne!(reference, source.id);
        assert!(
            submit(&target, source.id, "catalog", json!({}), cx)
                .await
                .is_err()
        );
        let mut writes = vec![write];
        if engine.is_sql() {
            writes.push(format!("INSERT INTO {object} VALUES (1, '{marker}')"));
        }
        for write in writes {
            let mutation = submit(
                &target,
                reference,
                "request_change",
                json!({"text":write}),
                cx,
            );
            answer(cx, &write, "Apply once");
            mutation.await.expect("approved change");
        }
        if engine == Engine::Redis {
            search::test_key_search(&panel, &source, &object, cx).await;
        }
        let catalog = submit(&target, reference, "catalog", json!({}), cx)
            .await
            .expect("catalog");
        assert!(
            catalog.to_string().contains(&object),
            "{engine:?} should find new object"
        );
        let result = submit(
            &target,
            reference,
            "query",
            json!({"text":read, "show":true}),
            cx,
        );
        answer(cx, &marker, "Share this sample");
        let result = result.await.expect("read query");
        assert!(
            result.to_string().contains(&marker) && !result.to_string().contains(secret.as_str())
        );
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .is_some_and(|item| item.tab_content_text(0, cx).contains(engine.label()))
        }));
        if configured.lists_databases() {
            let previous = panel.read_with(cx, |panel, _| {
                panel
                    .share_for(&source, target.thread_id())
                    .expect("authorized session")
                    .session
                    .clone()
            });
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
            let second_reference =
                access(&panel, &second, &target, "Metadata only", cx).expect("second share");
            assert_ne!(second_reference, reference);
            let granted = panel.read_with(cx, |panel, _| {
                panel
                    .share_for(&second, target.thread_id())
                    .expect("second grant")
                    .session
                    .clone()
            });
            assert_eq!(granted.grant(), Grant::Metadata);
            assert!(
                submit(&target, reference, "catalog", json!({}), cx)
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
                submit(&target, reference, "catalog", json!({}), cx)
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
