use super::*;
use crate::{Actor, Grant, Request, Session, Source};
use std::{env, path::PathBuf};
use uuid::Uuid;
use zeroize::Zeroizing;

#[test]
fn automatic_zero_is_not_a_stable_insert_identity() {
    for engine in [Engine::Mysql, Engine::Mariadb] {
        let schema = EditSchema::inspect(engine, vec![("id".into(), "INT".into(), 1, 1, 0, 1)])
            .expect("automatic");
        assert!(!schema.accepts_insert(0, Some("0")));
        assert!(schema.can_omit(0));
        assert!(schema.accepts_insert(0, Some("42")));
        assert!(schema.accepts(0, Some("0")));
    }
}

#[test]
fn integer_widths_are_checked_before_draft_review() {
    let schema = |engine, kind: &str| {
        EditSchema::inspect(engine, vec![("k".into(), kind.into(), 1, 1, 0, 0)]).expect("integer")
    };
    let mysql = schema(Engine::Mysql, "TINYINT UNSIGNED");
    assert!(mysql.accepts(0, Some("255")));
    assert!(!mysql.accepts(0, Some("-1")) && !mysql.accepts(0, Some("256")));
    let postgres = schema(Engine::Postgres, "INT2");
    assert!(postgres.accepts(0, Some("-32768")));
    assert!(!postgres.accepts(0, Some("32768")));
    let sqlite = schema(Engine::Sqlite, "INT");
    assert!(sqlite.accepts(0, Some("9223372036854775807")));
}

#[test]
fn exact_decimal_bounds_and_row_protections() -> Result<()> {
    let fixed = Decimal::parse(Engine::Postgres, "NUMERIC(6,2)")
        .ok_or_else(|| anyhow::anyhow!("Expected fixed numeric"))?;
    for valid in ["0", "0.00", "-0.01", "9999.99", "-9999.99", "42", "12.3"] {
        assert!(fixed.accepts(valid));
    }
    for invalid in [
        "",
        "-",
        "1.",
        "-.1",
        "-0.0",
        "+0",
        "00.9",
        "1.000",
        "10e2",
        " 12",
        "-10000",
        "１２.００",
        "NaN",
        "1,23",
    ] {
        assert!(!fixed.accepts(invalid));
    }
    let fractional = Decimal::parse(Engine::Mysql, "DECIMAL(2,2) UNSIGNED")
        .ok_or_else(|| anyhow::anyhow!("Expected unsigned fraction"))?;
    assert!(fractional.accepts("0.99"));
    assert!(!fractional.accepts("1.00") && !fractional.accepts("-0.01"));
    let columns = |kind: &str, key| {
        vec![
            ("id".to_string(), "INT".to_string(), key),
            ("price".to_string(), kind.to_string(), 0),
        ]
    };
    for (engine, kind) in [
        (Engine::Sqlite, "DECIMAL(10,2)"),
        (Engine::Sqlite, "NUMERIC(10,2)"),
        (Engine::Postgres, "NUMERIC"),
        (Engine::Postgres, "NUMERIC(2,-1)"),
        (Engine::Postgres, "NUMERIC(2,3)"),
        (Engine::Postgres, "FLOAT8"),
        (Engine::Mysql, "DECIMAL(10,2) UNSIGNED ZEROFILL"),
        (Engine::Mysql, "DECIMAL(66,2)"),
        (Engine::Mysql, "DOUBLE"),
        (Engine::Mysql, ""),
    ] {
        assert!(Schema::from_columns(engine, columns(kind, 1)).is_none());
    }
    assert!(Schema::from_columns(Engine::Mysql, columns("DECIMAL(10,2)", 0)).is_none());
    let schema = Schema::from_columns(Engine::Mysql, columns("DECIMAL(10,2)", 1))
        .ok_or_else(|| anyhow::anyhow!("Expected editable schema"))?;
    let mut page = Page::new(&["id", "price"]);
    assert!(page.push(vec![Some("1".into()), Some("9.99".into())]));
    assert!(schema.editable(&page));
    page.truncated = true;
    assert!(!schema.editable(&page));
    Ok(())
}

struct Fixture {
    session: Session,
    password: Zeroizing<String>,
    table: String,
    audit: PathBuf,
}

impl Fixture {
    async fn run(&self, operation: Operation, approved: bool) -> Result<Page> {
        Request::prepare(
            self.session.clone(),
            Actor::User,
            operation,
            self.audit.clone(),
        )
        .await?
        .execute(self.password.clone(), approved)
        .await
    }

    async fn query(&self, sql: String) -> Result<()> {
        self.run(Operation::Query(sql), true).await?;
        Ok(())
    }

    async fn browse(&self) -> Result<Page> {
        self.run(
            Operation::Browse {
                object: self.table.clone(),
                offset: 0,
            },
            false,
        )
        .await
    }

    fn change(&self, page: &Page, column: Option<&str>, value: Option<&str>) -> Result<Operation> {
        let row = page
            .rows
            .first()
            .ok_or_else(|| anyhow::anyhow!("Missing test row"))?;
        Ok(Operation::Edit {
            object: self.table.clone(),
            original: page
                .columns
                .iter()
                .cloned()
                .zip(row.iter().cloned())
                .collect(),
            column: column.map(str::to_owned),
            value: value.map(str::to_owned),
        })
    }

    async fn exercise(&self) -> Result<()> {
        let table = &self.table;
        self.query(format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, title TEXT, amount DECIMAL(30,8) UNIQUE, fee NUMERIC(6,2))")).await?;
        self.query(format!(
            "INSERT INTO {table} VALUES
            (1, 'first', 12345678901234567890.12345678, 0.01),
            (2, 'second', 12345678901234567890.12345679, NULL)"
        ))
        .await?;
        let original = self.browse().await?;
        assert!(
            original.editable,
            "{:?} should allow exact decimal edits",
            self.session.source().engine
        );
        assert_eq!(
            original.rows[0][2].as_deref(),
            Some("12345678901234567890.12345678")
        );
        let update = self.change(&original, Some("title"), Some("changed"))?;
        assert!(self.run(update.clone(), false).await.is_err());
        assert_eq!(self.run(update, true).await?.affected, 1);
        let page = self.browse().await?;
        assert_eq!(page.rows[0][1].as_deref(), Some("changed"));
        self.query(format!(
            "UPDATE {table} SET amount=12345678901234567890.12345680 WHERE id=1"
        ))
        .await?;
        for stale in [
            self.change(&page, Some("title"), Some("stale"))?,
            self.change(&page, None, None)?,
        ] {
            assert!(self.run(stale, true).await.is_err());
        }
        let latest = self.browse().await?;
        assert_eq!(latest.rows[0][1].as_deref(), Some("changed"));
        assert_eq!(
            latest.rows[0][2].as_deref(),
            Some("12345678901234567890.12345680")
        );
        for invalid in [
            "1e2",
            "NaN",
            "Infinity",
            "1.123456789",
            "99999999999999999999999.00",
            "1' OR TRUE --",
            "12345678901234567890.12345679",
        ] {
            let change = self.change(&latest, Some("amount"), Some(invalid))?;
            assert!(self.run(change, true).await.is_err());
        }
        assert_eq!(self.browse().await?.rows, latest.rows);
        let change = self.change(
            &latest,
            Some("amount"),
            Some("-12345678901234567890.12345681"),
        )?;
        assert_eq!(self.run(change, true).await?.affected, 1);
        let exact = self.browse().await?;
        assert_eq!(
            exact.rows[0][2].as_deref(),
            Some("-12345678901234567890.12345681")
        );
        let change = self.change(&exact, Some("fee"), None)?;
        assert_eq!(self.run(change, true).await?.affected, 1);
        let cleared = self.browse().await?;
        assert_eq!(cleared.rows[0][3], None);
        let change = self.change(&cleared, Some("fee"), Some("12.3"))?;
        assert_eq!(self.run(change, true).await?.affected, 1);
        let changed = self.browse().await?;
        assert_eq!(changed.rows[0][3].as_deref(), Some("12.30"));
        let delete = self.change(&changed, None, None)?;
        assert_eq!(self.run(delete.clone(), true).await?.affected, 1);
        assert!(self.run(delete, true).await.is_err());
        let remaining = self.browse().await?;
        assert_eq!(remaining.rows, original.rows[1..]);
        let pending = self.change(&remaining, Some("fee"), Some("100.00"))?;
        let endpoint = crate::transport::open(self.session.source()).await?;
        let trigger = format!("protect_{}", self.session.id.simple());
        match self.session.source().engine {
            Engine::Mysql | Engine::Mariadb => {
                super::super::open_mysql(&endpoint, &self.password)
                    .await?
                    .execute(
                        format!(
                            "CREATE TRIGGER {trigger} BEFORE UPDATE ON {table}
                        FOR EACH ROW SET NEW.title='trigger'"
                        )
                        .as_str(),
                    )
                    .await?;
            }
            Engine::Postgres => {
                super::super::open_postgres(&endpoint,&self.password,"Luma edit test").await?
                    .execute(format!("CREATE TRIGGER {trigger} BEFORE UPDATE ON {table}
                        FOR EACH ROW EXECUTE FUNCTION pg_catalog.suppress_redundant_updates_trigger()").as_str()).await?;
            }
            _ => bail!("Expected a network SQL fixture"),
        }
        assert!(self.run(pending, true).await.is_err());
        let protected = self.browse().await?;
        assert!(!protected.editable);
        assert_eq!(protected.rows, remaining.rows);
        Ok(())
    }

    async fn exercise_batch(&self) -> Result<()> {
        let table = &self.table;
        self.query(format!("CREATE TABLE {table} (tenant INTEGER NOT NULL, id BIGINT NOT NULL, title TEXT, amount DECIMAL(20,3), PRIMARY KEY(tenant,id))")).await?;
        self.query(format!(
            "INSERT INTO {table} VALUES (1,1,'one',NULL),(1,2,'two',1.001)"
        ))
        .await?;
        let original = Arc::new(self.browse().await?);
        let changes = || {
            vec![
                update(0, "updated"),
                EditChange::Delete { row: 1 },
                EditChange::Insert {
                    values: vec![
                        (0, Some("2".into())),
                        (1, Some("1".into())),
                        (2, Some("inserted".into())),
                        (3, Some("12345678901234567.123".into())),
                    ],
                },
            ]
        };
        let pending = batch_operation(original.clone(), changes())?;
        self.query(format!(
            "UPDATE {table} SET amount=1.002 WHERE tenant=1 AND id=2"
        ))
        .await?;
        let conflict = self
            .run(pending, true)
            .await
            .expect_err("second row changed");
        assert_eq!(
            conflict
                .downcast_ref::<EditRollback>()
                .and_then(|error| error.change),
            Some(1)
        );
        let fresh = Arc::new(self.browse().await?);
        assert_eq!(fresh.rows[0], original.rows[0]);
        let result = self.run(batch_operation(fresh, changes())?, true).await?;
        assert_eq!(result.affected, 3);
        let latest = self.browse().await?;
        assert_eq!(latest.rows.len(), 2);
        assert_eq!(latest.rows[0][2].as_deref(), Some("updated"));
        assert_eq!(latest.rows[1][3].as_deref(), Some("12345678901234567.123"));
        self.query(format!("DROP TABLE {table}")).await?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "Requires isolated PostgreSQL, MySQL and MariaDB fixtures"]
async fn live_decimal_updates_and_deletes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for (engine, variable) in [
        (Engine::Mysql, "MYSQL"),
        (Engine::Mariadb, "MARIADB"),
        (Engine::Postgres, "POSTGRES"),
    ] {
        let source = Source {
            id: Uuid::new_v4(),
            name: engine.label().into(),
            engine,
            host: "127.0.0.1".into(),
            port: env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))?.parse()?,
            user: "luma".into(),
            database: "luma".into(),
            tls: false.into(),
            ca_cert: String::new(),
            route: Default::default(),
            read_only: false,
            production: false,
        };
        let fixture = Fixture {
            table: format!("decimal_orders_{}", source.id.simple()),
            session: Session::new(source, Grant::None),
            password: Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
            audit: directory.path().join("audit.log"),
        };
        fixture
            .exercise_batch()
            .await
            .map_err(|error| error.context(engine.label()))?;
        fixture
            .exercise()
            .await
            .map_err(|error| error.context(engine.label()))?;
    }
    Ok(())
}

// The process-wide request limit is shared with other fixture suites.
static SQLITE_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn sqlite_fixture(directory: &tempfile::TempDir, name: &str) -> Result<Fixture> {
    let path = directory.path().join(name);
    std::fs::File::create_new(&path)?;
    let source = Source {
        id: Uuid::new_v4(),
        name: "Test".into(),
        route: Default::default(),
        engine: Engine::Sqlite,
        host: String::new(),
        port: 0,
        user: String::new(),
        database: path.to_string_lossy().into_owned(),
        tls: false.into(),
        ca_cert: String::new(),
        read_only: false,
        production: false,
    };
    let mut connection = super::super::open_sqlite(&source, true).await?;
    connection.execute(
        "CREATE TABLE orders (tenant INTEGER, id INTEGER, title TEXT, status TEXT DEFAULT 'open',
         PRIMARY KEY(tenant, id));
         INSERT INTO orders VALUES (1, 10, 'first', NULL), (1, 20, 'second', 'open');"
    ).await?;
    connection.close().await?;
    Ok(Fixture {
        session: Session::new(source, Grant::None),
        password: Zeroizing::new(String::new()),
        table: "orders".into(),
        audit: directory.path().join("audit.log"),
    })
}

#[tokio::test]
async fn sqlite_replacement_between_review_and_dispatch_is_rejected() -> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "original.db").await?;
    let replacement = sqlite_fixture(&directory, "replacement.db").await?;
    let original = fixture.browse().await?;
    let pending = Request::prepare(
        fixture.session.clone(),
        Actor::User,
        fixture.change(&original, Some("title"), Some("never apply"))?,
        fixture.audit.clone(),
    )
    .await?;
    let current = &fixture.session.source().database;
    std::fs::rename(current, directory.path().join("moved.db"))?;
    std::fs::rename(&replacement.session.source().database, current)?;
    assert!(
        pending
            .execute(fixture.password.clone(), true)
            .await
            .is_err()
    );
    let mut connection = super::super::open_sqlite(fixture.session.source(), false).await?;
    let value: String = sqlx::query_scalar("SELECT title FROM orders WHERE id=10")
        .fetch_one(&mut connection)
        .await?;
    assert_eq!(value, "first");
    assert!(!fixture.session.target_is_current());
    Ok(())
}

#[tokio::test]
async fn sqlite_known_rollback_does_not_report_an_unknown_write() -> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "conflict.db").await?;
    let original = fixture.browse().await?;
    let pending = fixture.change(&original, Some("title"), Some("local"))?;
    fixture
        .query("UPDATE orders SET title='external' WHERE id=10".into())
        .await?;
    assert!(fixture.run(pending, true).await.is_err());
    let history = std::fs::read_to_string(&fixture.audit)?;
    assert!(history.contains("\trolled-back"));
    assert!(!history.contains("\tunknown"));
    assert!(!history.contains("local") && !history.contains("external"));
    Ok(())
}

fn update(row: usize, title: &str) -> EditChange {
    EditChange::Update {
        row,
        values: vec![(2, Some(title.into()))],
    }
}

fn batch_operation(page: Arc<Page>, changes: Vec<EditChange>) -> Result<Operation> {
    Ok(Operation::EditBatch(Box::new(EditBatch::new(
        page, changes,
    )?)))
}

#[tokio::test]
async fn sqlite_batch_previews_bound_parameters_and_issues_one_audited_request() -> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "batch.db").await?;
    let original = Arc::new(fixture.browse().await?);
    let payload = "中文\t\n'; DELETE FROM orders; --";
    let batch = EditBatch::new(
        original.clone(),
        vec![
            EditChange::Update {
                row: 0,
                values: vec![(2, Some(payload.into())), (3, Some(String::new()))],
            },
            EditChange::Delete { row: 1 },
            EditChange::Insert {
                values: vec![(0, Some("2".into())), (1, Some("10".into())), (2, None)],
            },
        ],
    )?;
    let update = batch.statements(0)?;
    let statement = update
        .first()
        .ok_or_else(|| anyhow::anyhow!("Missing review"))?;
    assert!(
        statement
            .sql
            .starts_with("UPDATE OR ABORT \"orders\" SET \"title\" = ?, \"status\" = ?")
    );
    assert!(statement.sql.contains("\"status\" IS NULL"));
    assert!(!statement.sql.contains(payload));
    assert_eq!(
        statement
            .parameters
            .iter()
            .map(Option::as_deref)
            .collect::<Vec<_>>(),
        [
            Some(payload),
            Some(""),
            Some("1"),
            Some("10"),
            Some("first")
        ]
    );
    assert!(!format!("{batch:?}").contains(payload));
    let id = batch.id().to_string();
    let operation = Operation::EditBatch(Box::new(batch.clone()));
    assert!(fixture.run(operation.clone(), false).await.is_err());
    assert!(!batch.dispatched());
    assert_eq!(fixture.browse().await?.rows, original.rows);
    let result = fixture.run(operation.clone(), true).await?;
    assert!(batch.dispatched());
    assert_eq!(result.affected, 3);
    assert_eq!(result.result_id, Some(batch.id()));
    assert!(fixture.run(operation, true).await.is_err());
    let changes = fixture.browse().await?;
    assert_eq!(
        changes.rows,
        vec![
            vec![
                Some("1".into()),
                Some("10".into()),
                Some(payload.into()),
                Some(String::new())
            ],
            vec![
                Some("2".into()),
                Some("10".into()),
                None,
                Some("open".into())
            ],
        ]
    );
    let history = std::fs::read_to_string(&fixture.audit)?;
    assert_eq!(
        history
            .lines()
            .filter(|line| line.contains(&id) && line.ends_with("approved-dispatch"))
            .count(),
        1
    );
    assert!(!history.contains(payload));
    Ok(())
}

#[tokio::test]
async fn sqlite_second_composite_key_conflict_rolls_back_then_fresh_review_succeeds() -> Result<()>
{
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "race.db").await?;
    let original = Arc::new(fixture.browse().await?);
    let edits = || vec![update(0, "one"), update(1, "two")];
    let operation = batch_operation(original.clone(), edits())?;
    fixture
        .query("UPDATE orders SET status='concurrent' WHERE tenant=1 AND id=20".into())
        .await?;
    let error = fixture
        .run(operation, true)
        .await
        .expect_err("second row is stale");
    assert_eq!(
        error
            .downcast_ref::<EditRollback>()
            .and_then(|rollback| rollback.change),
        Some(1)
    );
    let fresh = Arc::new(fixture.browse().await?);
    assert_eq!(fresh.rows[0], original.rows[0]);
    assert_eq!(fresh.rows[1][3].as_deref(), Some("concurrent"));
    assert_eq!(
        fixture
            .run(batch_operation(fresh, edits())?, true)
            .await?
            .affected,
        2
    );
    let latest = fixture.browse().await?;
    assert_eq!(latest.rows[0][2].as_deref(), Some("one"));
    assert_eq!(latest.rows[1][2].as_deref(), Some("two"));
    assert_eq!(latest.rows[1][3].as_deref(), Some("concurrent"));
    Ok(())
}

#[tokio::test]
async fn sqlite_empty_table_insert_preserves_explicit_null_empty_string_and_defaults() -> Result<()>
{
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let mut fixture = sqlite_fixture(&directory, "empty.db").await?;
    fixture.table = "notes".into();
    fixture.query("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL, detail TEXT DEFAULT 'hello')".into()).await?;
    let page = Arc::new(fixture.browse().await?);
    assert!(!page.editable && page.rows.is_empty() && page.can_insert());
    let schema = page
        .edit_schema
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Missing schema"))?;
    assert!(schema.can_omit(0) && !schema.can_omit(1) && schema.can_omit(2));
    assert!(!schema.accepts(0, None) && !schema.accepts(1, None));
    assert!(EditBatch::new(page.clone(), vec![EditChange::Insert { values: vec![] }]).is_err());
    let operation = batch_operation(
        page,
        vec![
            EditChange::Insert {
                values: vec![(1, Some(String::new())), (2, None)],
            },
            EditChange::Insert {
                values: vec![(1, Some("NULL".into()))],
            },
        ],
    )?;
    assert_eq!(fixture.run(operation, true).await?.affected, 2);
    assert_eq!(
        fixture.browse().await?.rows,
        vec![
            vec![Some("1".into()), Some(String::new()), None],
            vec![Some("2".into()), Some("NULL".into()), Some("hello".into())],
        ]
    );
    Ok(())
}

#[tokio::test]
async fn batch_is_bound_to_a_user_session_and_rejects_invalid_rows_and_late_schema_changes()
-> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "bound.db").await?;
    let original = Arc::new(fixture.browse().await?);
    for changes in [
        vec![
            EditChange::Update {
                row: 0,
                values: vec![(1, Some("20".into()))],
            },
            update(1, "must not target row 0"),
        ],
        vec![update(1, "bad"), update(1, "again")],
        vec![update(2, "out of range")],
        vec![update(0, &"x".repeat(MAX_CELL + 1))],
        vec![EditChange::Update {
            row: 0,
            values: vec![(0, None)],
        }],
        vec![EditChange::Update {
            row: 0,
            values: vec![(1, Some("10.2".into()))],
        }],
        vec![EditChange::Insert {
            values: vec![(1, Some("12".into()))],
        }],
        vec![EditChange::Update {
            row: 0,
            values: vec![(2, Some("x".into())), (2, Some("y".into()))],
        }],
    ] {
        assert!(EditBatch::new(original.clone(), changes).is_err());
    }
    let operation = batch_operation(original.clone(), vec![update(1, "new")])?;
    let grant = fixture.session.share(Grant::Data)?;
    assert!(
        Request::prepare(
            grant,
            Actor::Agent {
                thread: 2,
                call: Uuid::new_v4()
            },
            operation.clone(),
            fixture.audit.clone()
        )
        .await
        .is_err()
    );
    assert!(
        Request::prepare(
            fixture.session.renew(Grant::None),
            Actor::User,
            operation.clone(),
            fixture.audit.clone()
        )
        .await
        .is_err()
    );
    let mut source = fixture.session.source().clone();
    source.read_only = true;
    assert!(source.risk(&operation).is_err());
    source.read_only = false;
    source.production = true;
    assert!(source.risk(&operation).is_err());
    fixture
        .query("ALTER TABLE orders ADD COLUMN later TEXT".into())
        .await?;
    assert!(
        fixture
            .run(operation, true)
            .await
            .is_err_and(|error| error.is::<EditRollback>())
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_cascade_or_unique_replace_cannot_partially_apply_a_batch() -> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "cascades.db").await?;
    let mut connection = super::super::open_sqlite(fixture.session.source(), true).await?;
    connection
        .execute(
            "CREATE TABLE child(tenant INTEGER, id INTEGER,
        FOREIGN KEY(tenant,id) REFERENCES orders(tenant,id) ON DELETE CASCADE);
        INSERT INTO child VALUES (1,20);",
        )
        .await?;
    let original = Arc::new(fixture.browse().await?);
    let operation = batch_operation(
        original.clone(),
        vec![update(0, "changed"), EditChange::Delete { row: 1 }],
    )?;
    assert!(
        fixture
            .run(operation, true)
            .await
            .is_err_and(|error| error.is::<EditRollback>())
    );
    assert_eq!(fixture.browse().await?.rows, original.rows);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM child")
        .fetch_one(&mut connection)
        .await?;
    assert_eq!(count, 1);
    let operation = batch_operation(
        original.clone(),
        vec![
            update(0, "changed"),
            EditChange::Insert {
                values: vec![(0, Some("1".into())), (1, Some("20".into()))],
            },
        ],
    )?;
    assert!(
        fixture
            .run(operation, true)
            .await
            .is_err_and(|error| error.is::<EditRollback>())
    );
    assert_eq!(fixture.browse().await?.rows, original.rows);
    Ok(())
}

#[tokio::test]
async fn failed_dispatch_and_lost_commit_receipts_have_distinct_safe_audit_states() -> Result<()> {
    let _guard = SQLITE_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let fixture = sqlite_fixture(&directory, "status.db").await?;
    let page = Arc::new(fixture.browse().await?);
    for dispatched in [false, true] {
        let batch = EditBatch::new(page.clone(), vec![update(0, "local")])?;
        let operation = Operation::EditBatch(Box::new(batch.clone()));
        let request = Request::prepare(
            fixture.session.clone(),
            Actor::User,
            operation.clone(),
            fixture.audit.clone(),
        )
        .await?;
        batch.0.dispatched.store(dispatched, Ordering::Release);
        let outcome = request
            .finish_result(Ok(Err(anyhow::anyhow!("driver details omitted"))))
            .await;
        let error = outcome.expect_err("failed receipt");
        assert!(!error.to_string().contains("driver details"));
        let history = std::fs::read_to_string(&fixture.audit)?;
        let status = if dispatched { "unknown" } else { "not-sent" };
        assert!(
            history
                .lines()
                .any(|line| line.contains(&batch.id().to_string()) && line.ends_with(status))
        );
        if dispatched {
            assert!(
                Request::prepare(
                    fixture.session.clone(),
                    Actor::User,
                    operation,
                    fixture.audit.clone()
                )
                .await
                .is_err()
            );
        }
    }
    Ok(())
}
