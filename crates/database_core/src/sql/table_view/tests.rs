use super::*;
use crate::{Actor, Engine, Grant, Operation, Page, Request, Session, Source, sql};
use anyhow::Result;
use futures::{StreamExt as _, channel::mpsc};
use std::{path::Path, sync::Arc};
use uuid::Uuid;
use zeroize::Zeroizing;

fn filter(column: &str, operator: FilterOperator, value: &str) -> TableFilter {
    TableFilter {
        column: column.into(),
        operator,
        value: value.into(),
    }
}

fn sort(column: &str, descending: bool) -> TableSort {
    TableSort {
        column: column.into(),
        descending,
    }
}

fn browse(object: &str, offset: u64) -> Operation {
    Operation::Browse {
        object: object.into(),
        offset,
    }
}

async fn export(
    session: &Session,
    secret: &str,
    audit: &Path,
    operation: Operation,
    page: &Page,
) -> Result<Vec<Vec<Option<String>>>> {
    let (sender, mut receiver) = mpsc::channel(1);
    let request =
        Request::prepare(session.clone(), Actor::User, operation, audit.to_owned()).await?;
    let transfer =
        request.stream_export(Zeroizing::new(secret.into()), page, Arc::default(), sender);
    let reader = async {
        let mut rows = Vec::new();
        while let Some(batch) = receiver.next().await {
            rows.extend(batch.rows);
        }
        rows
    };
    let (receipt, rows) = tokio::join!(transfer, reader);
    let receipt = receipt?;
    assert_eq!(receipt.rows(), rows.len() as u64);
    receipt.finish(false).await?;
    Ok(rows)
}

#[tokio::test]
async fn sqlite_browse_and_export() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    exercise(&sqlite_source(&file), "").await
}

fn sqlite_source(file: &tempfile::NamedTempFile) -> Source {
    Source {
        engine: Engine::Sqlite,
        id: Uuid::new_v4(),
        name: "Table view fixture".into(),
        host: String::new(),
        port: 0,
        user: String::new(),
        database: file.path().to_string_lossy().into_owned(),
        tls: false.into(),
        ca_cert: String::new(),
        route: Default::default(),
        production: false,
        read_only: false,
    }
}

#[tokio::test]
async fn sqlite_boolean_filters_preserve_literals_and_nulls_in_export() -> Result<()> {
    use FilterOperator::*;
    let directory = tempfile::tempdir()?;
    let audit = directory.path().join("audit");
    let file = tempfile::NamedTempFile::new()?;
    let source = sqlite_source(&file);
    let mut connection = sql::open_sqlite(&source, true).await?;
    connection
        .execute(
            "CREATE TABLE switches(id INTEGER PRIMARY KEY,enabled BOOL,visible BOOLEAN);
        INSERT INTO switches VALUES (1, FALSE, 0), (2, TRUE, 1), (3,NULL,NULL)",
        )
        .await?;
    let session = Session::new(source, Grant::None);
    for column in ["enabled", "visible"] {
        for (operator, value, expected) in [
            (NotEqual, "false", "2"),
            (Equal, "TRUE", "2"),
            (Equal, "0", "1"),
            (Equal, "False", "1"),
        ] {
            let operation = browse("switches", 0);
            let page = Request::prepare(
                session.clone(),
                Actor::User,
                operation.clone(),
                audit.clone(),
            )
            .await?
            .browse_table(
                Zeroizing::default(),
                TableView {
                    filters: vec![filter(column, operator, value)],
                    ..Default::default()
                },
            )
            .await?;
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0][0].as_deref(), Some(expected));
            assert_eq!(
                export(&session, "", &audit, operation, &page).await?,
                page.rows
            );
        }
        assert!(
            Request::prepare(
                session.clone(),
                Actor::User,
                browse("switches", 0),
                audit.clone()
            )
            .await?
            .browse_table(
                Zeroizing::default(),
                TableView {
                    filters: vec![filter(column, NotEqual, "unknown")],
                    ..Default::default()
                }
            )
            .await
            .is_err()
        );
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_byte_budget_and_quoted_identifiers() -> Result<()> {
    use sqlx::Executor as _;
    let directory = tempfile::tempdir()?;
    let file = tempfile::NamedTempFile::new()?;
    let mut source = sqlite_source(&file);
    let mut connection = sql::open_sqlite(&source, true).await?;
    connection.execute(
        r#"CREATE TABLE "ledger""projection" ("select" INTEGER PRIMARY KEY, "note""value" TEXT, picture BLOB);
        WITH RECURSIVE ids(id) AS (VALUES (1) UNION ALL SELECT id+1 FROM ids WHERE id<40)
        INSERT INTO "ledger""projection" SELECT id,
        CASE WHEN id=40 THEN printf('%020000d',id) ELSE printf('%015000d',id) END, X'0001' FROM ids"#
    ).await?;
    source.read_only = true;
    source.production = true;
    let session = Session::new(source, Grant::None);
    let fetch = async |offset| {
        Request::prepare(
            session.clone(),
            Actor::User,
            browse("ledger\"projection", offset),
            directory.path().join("audit"),
        )
        .await?
        .browse_table(
            Zeroizing::default(),
            TableView {
                filters: vec![filter("note\"value", FilterOperator::StartsWith, "00")],
                sort: vec![sort("select", false)],
                page_size: 50,
            },
        )
        .await
    };
    let first = fetch(0).await?;
    assert!(!first.truncated && !first.editable);
    assert_eq!(first.binary_cells[0], [false, false, true]);
    assert!(first.rows.len() < 40);
    let offset = first
        .next
        .ok_or_else(|| anyhow::anyhow!("Expected a second page"))?;
    assert_eq!(offset, first.rows.len() as u64);
    let second = fetch(offset).await?;
    assert_eq!(first.rows.len() + second.rows.len(), 40);
    assert_eq!(second.rows[0][0], Some((offset + 1).to_string()));
    assert!(second.next.is_none() && second.truncated && !second.editable);
    Ok(())
}

pub(in crate::sql) async fn exercise(source: &Source, secret: &str) -> Result<()> {
    use FilterOperator::*;
    let directory = tempfile::tempdir()?;
    let audit = directory.path().join("audit.log");
    let table = format!("view_{}", source.id.simple());
    let session = Session::new(source.clone(), Grant::Data);
    let execute = async |statement: String| {
        let operation = Operation::Query(statement);
        sql::execute(source, secret, &operation, source.risk(&operation)?).await
    };
    execute(format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, category INT, note TEXT)"
    ))
    .await?;
    let empty = Request::prepare(
        session.clone(),
        Actor::User,
        browse(&table, 0),
        audit.clone(),
    )
    .await?
    .execute(Zeroizing::new(secret.into()), false)
    .await?;
    assert_eq!(empty.columns, ["id", "category", "note"]);
    assert!(empty.rows.is_empty() && !empty.editable && empty.table_origin.is_some());
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &empty)
            .await?
            .is_empty()
    );
    for batch in 0..6 {
        let values = (1..=50)
            .map(|index| {
                let id = batch * 50 + index;
                let note = if id == 1 {
                    "NULL"
                } else if id == 300 {
                    "'O''Brien%_中文'"
                } else {
                    "'O''BrienXY中文'"
                };
                format!("({id},{},{note})", id % 2)
            })
            .collect::<Vec<_>>()
            .join(",");
        execute(format!("INSERT INTO {table} VALUES {values}")).await?;
    }
    let prepare = async |operation| {
        Request::prepare(session.clone(), Actor::User, operation, audit.clone()).await
    };
    let original = format!("SELECT id FROM {table} ORDER BY id LIMIT 229 OFFSET 10");
    let console = crate::SqlConsole::default();
    let read_page = async |operation| {
        prepare(operation)
            .await?
            .execute_console(Zeroizing::new(secret.into()), false, console.clone())
            .await
    };
    let first = read_page(Operation::Query(original.clone())).await?;
    assert_eq!(first.next, Some(200));
    assert_eq!(
        first.rows.first().and_then(|row| row.first()?.as_deref()),
        Some("11")
    );
    let follow = source.query_page(&original, 200).expect("safe next page");
    let last = read_page(follow).await?;
    assert_eq!(last.rows.len(), 29);
    assert_eq!(
        last.rows.first().and_then(|row| row.first()?.as_deref()),
        Some("211")
    );
    assert_eq!(
        last.rows.last().and_then(|row| row.first()?.as_deref()),
        Some("239")
    );
    assert_eq!(last.next, None);
    assert!(source.query_page(&original, 229).is_none());
    assert!(
        source
            .query_page(&format!("SELECT id FROM {table} ORDER BY id"), 200)
            .is_some()
    );
    for rejected in [
        "EXPLAIN SELECT 1",
        "UPDATE invoices SET id=2 WHERE id=1",
        "SELECT 1; SELECT 2",
        "SELECT 1 LIMIT 1+1",
        "VALUES (1), (2)",
        "SELECT 1 UNION ALL VALUES (2)",
    ] {
        assert!(source.query_page(rejected, 1).is_none(), "{rejected}");
    }
    let browse_page = async |offset, view| {
        prepare(browse(&table, offset))
            .await?
            .browse_table(Zeroizing::new(secret.into()), view)
            .await
    };
    let options = TableView {
        filters: vec![
            filter("id", Greater, "200"),
            filter("id", LessEqual, "280"),
            filter("note", StartsWith, "O'Brien"),
            filter("note", IsNotNull, ""),
        ],
        sort: vec![sort("category", true)],
        page_size: 25,
    };
    let page = browse_page(25, options.clone()).await?;
    assert_eq!(page.columns, ["id", "category", "note"]);
    assert_eq!(page.rows.len(), 25);
    assert_eq!(page.rows[0][0].as_deref(), Some("251"));
    assert_eq!(page.rows[15][0].as_deref(), Some("202"));
    assert_eq!(page.next, Some(50));
    assert!(!page.truncated && page.editable);
    assert_eq!(page.numeric_cells[0], [true, true, false]);
    assert_eq!(page.table_view.as_ref(), Some(&options));
    assert_eq!(
        prepare(browse(&table, 25))
            .await?
            .count_table(Zeroizing::new(secret.into()), &page)
            .await?,
        80
    );
    assert!(
        prepare(browse("other_table", 0))
            .await?
            .count_table(Zeroizing::new(secret.into()), &page)
            .await
            .is_err()
    );
    let rows = export(&session, secret, &audit, browse(&table, 25), &page).await?;
    assert_eq!(rows.len(), 80);
    assert_eq!(rows[0][0].as_deref(), Some("201"));
    assert_eq!(rows[25..50], page.rows);
    assert_eq!(rows[79][0].as_deref(), Some("280"));
    let last = browse_page(75, options.clone()).await?;
    assert_eq!(last.rows.len(), 5);
    assert_eq!(last.next, None);
    let mut swapped = page.clone();
    swapped.table_origin = last.table_origin;
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &swapped)
            .await
            .is_err()
    );
    for (operator, literal, expected) in [
        (Contains, "%_中文", Some("300")),
        (StartsWith, "O'Brien%_", Some("300")),
        (Equal, "O'Brien%_中文", Some("300")),
        (IsNull, "", Some("1")),
        (Contains, "private marker' OR 1=1; --", None),
    ] {
        let view = TableView {
            filters: vec![filter("note", operator, literal)],
            ..Default::default()
        };
        let matches = browse_page(0, view.clone()).await?;
        assert_eq!(matches.rows.len(), usize::from(expected.is_some()));
        assert_eq!(
            matches.rows.first().and_then(|row| row[0].as_deref()),
            expected
        );
        assert!(!format!("{view:?}").contains("private marker"));
        assert!(!serde_json::to_string(&matches)?.contains("private marker"));
    }
    assert!(!std::fs::read_to_string(&audit)?.contains("private marker"));
    let mut edited = page.clone();
    edited.table_view = Some(TableView::default());
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &edited)
            .await
            .is_err()
    );
    edited.table_view = None;
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &edited)
            .await
            .is_err()
    );
    let mut detached = page.clone();
    detached.table_origin = None;
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &detached)
            .await
            .is_err()
    );
    detached.table_view = None;
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &detached)
            .await
            .is_err()
    );
    let mut other = session.renew(Grant::Data);
    other.id = session.id;
    assert!(
        export(&other, secret, &audit, browse(&table, 0), &page)
            .await
            .is_err()
    );
    assert!(
        export(
            &session,
            secret,
            &audit,
            Operation::Query(format!("SELECT * FROM {table}")),
            &page
        )
        .await
        .is_err()
    );
    let second = format!("other_{}", source.id.simple());
    execute(format!(
        "CREATE TABLE {second} (id BIGINT PRIMARY KEY, category INT, note TEXT)"
    ))
    .await?;
    assert!(
        export(&session, secret, &audit, browse(&second, 0), &page)
            .await
            .is_err()
    );
    let agent = Actor::Agent {
        thread: 1,
        call: Uuid::new_v4(),
    };
    assert!(
        Request::prepare(session.clone(), agent, browse(&table, 0), audit.clone())
            .await?
            .browse_table(Zeroizing::new(secret.into()), options.clone())
            .await
            .is_err()
    );
    assert!(
        prepare(Operation::Query(format!("SELECT * FROM {table}")))
            .await?
            .browse_table(Zeroizing::new(secret.into()), options.clone())
            .await
            .is_err()
    );
    for column in [
        "ID",
        "nonexistent",
        "id DESC",
        "id\" OR TRUE --",
        "id` OR TRUE --",
    ] {
        let invalid = TableView {
            filters: vec![filter(column, Equal, "1")],
            ..Default::default()
        };
        assert!(browse_page(0, invalid).await.is_err());
    }
    execute(format!(
        "INSERT INTO {table} VALUES (9007199254740992, 5, ''),(9007199254740993, 5, '')"
    ))
    .await?;
    let exact = TableView {
        filters: vec![filter("id", Equal, "9007199254740993")],
        ..Default::default()
    };
    let integer = browse_page(0, exact).await?;
    assert_eq!(
        integer.rows,
        [[
            Some("9007199254740993".into()),
            Some("5".into()),
            Some("".into())
        ]]
    );
    assert_eq!(
        export(&session, secret, &audit, browse(&table, 0), &integer).await?,
        integer.rows
    );
    for invalid in ["abc", "09bad", "NaN", "Infinity", ""] {
        let view = TableView {
            filters: vec![filter("id", Less, invalid)],
            ..Default::default()
        };
        assert!(browse_page(0, view).await.is_err());
    }
    execute(format!(
        "ALTER TABLE {table} ADD COLUMN amount DECIMAL(30,8)"
    ))
    .await?;
    assert!(
        export(&session, secret, &audit, browse(&table, 0), &integer)
            .await
            .is_err()
    );
    if source.engine != Engine::Sqlite {
        execute(format!(
            "INSERT INTO {table} VALUES
            (311, 1, 'adjacent', 12345678901234567890.12345677),
            (312, 1, 'exact', 12345678901234567890.12345678)"
        ))
        .await?;
        let exact = TableView {
            filters: vec![filter("amount", Equal, "12345678901234567890.12345678")],
            ..Default::default()
        };
        let decimal = browse_page(0, exact).await?;
        assert_eq!(decimal.rows.len(), 1);
        assert_eq!(
            decimal.rows[0][3].as_deref(),
            Some("12345678901234567890.12345678")
        );
        assert!(decimal.numeric_cells[0][3]);
        assert_eq!(
            export(&session, secret, &audit, browse(&table, 0), &decimal).await?,
            decimal.rows
        );
    }
    let request = prepare(browse(&table, 0)).await?;
    if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
        indexed_text_filter(&session, secret, &audit, &table).await?;
    }
    ordinary_view(&session, secret, &audit, &table).await?;
    session.close();
    assert!(
        request
            .browse_table(Zeroizing::new(secret.into()), options)
            .await
            .is_err()
    );
    let log = std::fs::read_to_string(&audit)?;
    assert!(log.contains("browse-denied") && log.contains("export-denied"));
    assert!(!log.contains("O'Brien") && !log.contains(&table));
    Ok(())
}

async fn ordinary_view(session: &Session, secret: &str, audit: &Path, table: &str) -> Result<()> {
    let source = session.source();
    let name = format!("summary_{}", source.id.simple());
    let document = match source.engine {
        Engine::Sqlite => "'{}'",
        Engine::Postgres => "'{}'::jsonb",
        _ => "JSON_OBJECT()",
    };
    let statement = format!(
        "CREATE VIEW {name} AS SELECT id, category + 1 AS successor, note, amount, {document} AS payload FROM {table} WHERE id=1"
    );
    let endpoint = crate::transport::open(source).await?;
    match source.engine {
        Engine::Sqlite => {
            sql::open_sqlite(source, true)
                .await?
                .execute(statement.as_str())
                .await?;
        }
        Engine::Postgres => {
            sql::open_postgres(&endpoint, secret, "Luma test")
                .await?
                .execute(statement.as_str())
                .await?;
        }
        Engine::Mysql | Engine::Mariadb => {
            sql::open_mysql(&endpoint, secret)
                .await?
                .execute(statement.as_str())
                .await?;
        }
        _ => bail!("Expected SQL fixture"),
    }
    let operation = browse(&name, 0);
    let page = Request::prepare(
        session.clone(),
        Actor::User,
        operation.clone(),
        audit.to_owned(),
    )
    .await?
    .execute(Zeroizing::new(secret.into()), false)
    .await?;
    assert_eq!(
        page.columns,
        ["id", "successor", "note", "amount", "payload"]
    );
    assert_eq!(
        page.rows,
        [[
            Some("1".into()),
            Some("2".into()),
            None,
            None,
            Some("{}".into())
        ]]
    );
    assert!(!page.editable);
    assert_eq!(
        export(session, secret, audit, operation, &page).await?,
        page.rows
    );
    Ok(())
}

async fn indexed_text_filter(
    session: &Session,
    secret: &str,
    audit: &Path,
    table: &str,
) -> Result<()> {
    use sqlx::{Executor as _, Row as _};
    let engine = session.source().engine;
    let endpoint = crate::transport::open(session.source()).await?;
    let mut connection = sql::open_mysql(&endpoint, secret).await?;
    let names = format!("names_{}", session.id.simple());
    connection.execute(format!(
        "CREATE TABLE {names} (id INT PRIMARY KEY, name VARCHAR(40) CHARACTER SET latin1 COLLATE latin1_general_ci,
         INDEX by_name (name))"
    ).as_str()).await?;
    connection
        .execute(
            format!("INSERT INTO {names} SELECT id, CONCAT('User',id) FROM {table} WHERE id<=300")
                .as_str(),
        )
        .await?;
    let text = |value: &str| TableView {
        filters: vec![filter("name", FilterOperator::Equal, value)],
        ..Default::default()
    };
    let select = async |view| {
        Request::prepare(
            session.clone(),
            Actor::User,
            browse(&names, 0),
            audit.to_owned(),
        )
        .await?
        .browse_table(Zeroizing::new(secret.into()), view)
        .await
    };
    let view = text("USER285");
    let matching = select(view.clone()).await?;
    assert_eq!(
        matching.rows,
        [[Some("285".into()), Some("User285".into())]]
    );
    assert_eq!(
        export(session, secret, audit, browse(&names, 0), &matching).await?,
        matching.rows
    );
    assert!(select(text("汉字")).await.is_err());
    connection.execute("START TRANSACTION READ ONLY").await?;
    let plan = Plan::mysql(&mut connection, engine, &names, &view).await?;
    let explain = connection
        .fetch_one(format!("EXPLAIN {}", plan.sql).as_str())
        .await?;
    assert_eq!(
        explain.try_get_unchecked::<Option<&str>, _>("key")?,
        Some("by_name")
    );
    assert_eq!(explain.try_get_unchecked::<&str, _>("type")?, "ref");
    Ok(())
}

#[test]
fn validate_bounded_conditions() -> Result<()> {
    use FilterOperator::*;
    assert_eq!(TableView::default().page_size, 200);
    for page_size in [25, 50, 100, 200] {
        TableView {
            page_size,
            ..Default::default()
        }
        .validate(100)?;
    }
    for view in [
        TableView {
            page_size: 0,
            ..Default::default()
        },
        TableView {
            page_size: 26,
            ..Default::default()
        },
        TableView {
            filters: vec![filter("id", Equal, "1"); 5],
            ..Default::default()
        },
        TableView {
            filters: vec![filter("id", IsNull, "not empty")],
            ..Default::default()
        },
        TableView {
            filters: vec![filter("id", Equal, "x\0y")],
            ..Default::default()
        },
        TableView {
            filters: vec![filter("id", Equal, &"x".repeat(crate::MAX_CELL + 1))],
            ..Default::default()
        },
        TableView {
            sort: vec![sort("id", true), sort("id", false)],
            ..Default::default()
        },
        TableView {
            sort: vec![
                sort("a", true),
                sort("b", true),
                sort("c", true),
                sort("d", true),
            ],
            ..Default::default()
        },
    ] {
        assert!(view.validate(0).is_err());
    }
    assert!(TableView::default().validate(u64::MAX).is_err());
    Ok(())
}
