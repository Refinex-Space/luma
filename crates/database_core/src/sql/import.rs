use crate::{Engine, Operation, Page, Risk, Session};
use anyhow::{Result, bail, ensure};
use sqlx::{Connection as _, Executor as _};

pub(crate) struct Plan {
    object: String,
    expected: Page,
    count: u64,
}

#[derive(Debug)]
pub(crate) struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cannot verify import target. Refresh and preview again")
    }
}

impl std::error::Error for Changed {}

fn validate(engine: Engine, page: &Page) -> Result<()> {
    ensure!(!page.truncated && page.next.is_none(), Changed);
    let has = |kind: &str| {
        page.rows
            .iter()
            .any(|row| row.first().and_then(Option::as_deref) == Some(kind))
    };
    ensure!(!has("trigger") && has("column"), Changed);
    let regular = page.rows.iter().any(|row| {
        let [Some(kind), Some(name), Some(detail)] = row.as_slice() else {
            return false;
        };
        match engine {
            Engine::Sqlite => {
                kind == "table"
                    && has("schema version")
                    && detail.starts_with("CREATE TABLE")
                    && !detail.to_uppercase().contains("CONFLICT")
            }
            Engine::Postgres => kind == "relation" && name == "r",
            Engine::Mysql | Engine::Mariadb => {
                kind == "engine" && detail.eq_ignore_ascii_case("innodb") && has("ddl")
            }
            _ => false,
        }
    });
    ensure!(regular, Changed);
    Ok(())
}

impl Plan {
    pub(crate) fn new(
        engine: Engine,
        operation: &Operation,
        object: String,
        expected: Page,
        count: u64,
    ) -> Result<Self> {
        let Operation::Query(statement) = operation else {
            bail!(Changed)
        };
        ensure!((1..=100).contains(&count) && engine.is_sql(), Changed);
        super::validate_identifier(&object)?;
        let quoted = super::quote(engine, &object)?;
        ensure!(
            statement.starts_with(&format!("INSERT INTO {quoted} (")),
            Changed
        );
        validate(engine, &expected)?;
        Ok(Self {
            object,
            expected,
            count,
        })
    }

    fn check(&self, engine: Engine, current: Page) -> Result<()> {
        validate(engine, &current)?;
        // Refuse a changed column order as well as changed names, definitions, indexes or identity.
        ensure!(self.expected.rows == current.rows, Changed);
        Ok(())
    }

    pub(crate) async fn execute(
        &self,
        session: &Session,
        secret: &str,
        operation: &Operation,
    ) -> Result<Page> {
        let source = session.source();
        ensure!(source.risk(operation)? == Risk::Write, Changed);
        let Operation::Query(statement) = operation else {
            bail!(Changed)
        };
        let endpoint = crate::transport::open(source).await?;
        let description = Operation::Describe(self.object.clone());
        let table = super::quote(source.engine, &self.object)?;
        macro_rules! apply {
            ($transaction:ident, $describe:ident) => {{
                let page = super::$describe(&mut $transaction, &description, &self.object)
                    .await
                    .map_err(|_| Changed)?;
                self.check(source.engine, page)?;
                ensure!(session.target_is_current(), Changed);
                let count = sqlx::query(statement)
                    .execute(&mut *$transaction)
                    .await?
                    .rows_affected();
                if count != self.count || !session.target_is_current() {
                    $transaction.rollback().await?;
                    bail!(Changed);
                }
                $transaction.commit().await?;
            }};
        }
        match source.engine {
            Engine::Sqlite => {
                let mut connection = super::open_sqlite(source, true).await?;
                super::check_sqlite_target(&mut connection, session).await?;
                let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
                apply!(transaction, sqlite_description);
            }
            Engine::Postgres => {
                let mut connection =
                    super::open_postgres(&endpoint, secret, "Luma Database import").await?;
                let mut transaction = connection.begin().await?;
                transaction
                    .execute(
                        format!("LOCK TABLE ONLY {table} IN SHARE ROW EXCLUSIVE MODE").as_str(),
                    )
                    .await
                    .map_err(|_| Changed)?;
                sqlx::query("SELECT 1 FROM pg_catalog.pg_class t JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
                    WHERE t.relname=$1 AND n.nspname=current_schema() AND t.relkind='r'
                    AND pg_catalog.pg_table_is_visible(t.oid) AND NOT t.relhasrules AND NOT t.relispartition
                    AND NOT t.relhassubclass AND NOT t.relrowsecurity")
                    .bind(&self.object).fetch_one(&mut *transaction).await.map_err(|_|Changed)?;
                apply!(transaction, postgres_description);
            }
            Engine::Mysql | Engine::Mariadb => {
                let mut connection = super::open_mysql(&endpoint, secret).await?;
                let mut transaction = connection.begin().await?;
                // The read holds a metadata lock through commit.
                transaction
                    .execute(format!("SELECT * FROM {table} WHERE FALSE").as_str())
                    .await
                    .map_err(|_| Changed)?;
                ensure!(
                    super::mysql_can_inspect_triggers(&mut transaction, &self.object).await?,
                    Changed
                );
                apply!(transaction, mysql_description);
            }
            _ => bail!(Changed),
        }
        Ok(Page {
            affected: self.count,
            ..Page::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{Actor, Engine, Grant, Operation, Request, Session, Source};
    use anyhow::Result;
    use sqlx::Executor;
    use uuid::Uuid;
    use zeroize::Zeroizing;

    #[tokio::test]
    async fn refuses_a_trigger_created_after_preview() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("data.sqlite");
        let audit = directory.path().join("audit");
        std::fs::File::create_new(&path)?;
        let source = Source {
            id: Uuid::new_v4(),
            name: "fixture".into(),
            database: path.to_string_lossy().into_owned(),
            route: Default::default(),
            engine: Engine::Sqlite,
            host: String::new(),
            user: String::new(),
            port: 0,
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        let mut other = super::super::open_sqlite(&source, true).await?;
        other
            .execute("CREATE TABLE books (id INTEGER PRIMARY KEY)")
            .await?;
        other
            .execute("CREATE TABLE side_effects (id INTEGER)")
            .await?;
        let session = Session::new(source, Grant::None);
        let preview = Request::prepare(
            session.clone(),
            Actor::User,
            Operation::Describe("books".into()),
            audit.clone(),
        )
        .await?
        .execute(Zeroizing::default(), false)
        .await?;
        assert!(!preview.truncated);
        let pending = Request::prepare(
            session,
            Actor::User,
            Operation::Query("INSERT INTO \"books\" (\"id\") VALUES\n(1)".into()),
            audit,
        )
        .await?;
        let pending = pending.with_import("books".into(), preview, 1)?;
        other.execute("CREATE TRIGGER after_insert AFTER INSERT ON books BEGIN INSERT INTO side_effects VALUES (new.id); END").await?;
        let result = pending.execute(Zeroizing::default(), true).await;
        let written: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM books) + (SELECT count(*) FROM side_effects)",
        )
        .fetch_one(&mut other)
        .await?;
        assert_eq!(written, 0);
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires script/test-database.mjs"]
    async fn live_import_rechecks_metadata_and_rolls_back_count_mismatches() -> Result<()> {
        use std::env;
        let directory = tempfile::tempdir()?;
        let audit = directory.path().join("audit");
        let secret = Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        for (engine, variable) in [
            (Engine::Postgres, "POSTGRES"),
            (Engine::Mysql, "MYSQL"),
            (Engine::Mariadb, "MARIADB"),
        ] {
            let session = Session::new(
                Source {
                    id: Uuid::new_v4(),
                    name: "fixture".into(),
                    database: "luma".into(),
                    route: Default::default(),
                    engine,
                    host: "127.0.0.1".into(),
                    user: "luma".into(),
                    port: env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))?.parse()?,
                    tls: false.into(),
                    ca_cert: String::new(),
                    read_only: false,
                    production: false,
                },
                Grant::None,
            );
            let table = format!("import_{}", session.id.simple());
            let quoted = super::super::quote(engine, &table)?;
            let request = async |operation| {
                Request::prepare(session.clone(), Actor::User, operation, audit.clone()).await
            };
            let run = async |statement| {
                request(Operation::Query(statement))
                    .await?
                    .execute(secret.clone(), true)
                    .await
            };
            run(format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY)")).await?;
            let preview = request(Operation::Describe(table.clone()))
                .await?
                .execute(secret.clone(), false)
                .await?;
            let import = async |id, count| {
                request(Operation::Query(format!(
                    "INSERT INTO {quoted} (id) VALUES\n({id})"
                )))
                .await?
                .with_import(table.clone(), preview.clone(), count)
            };
            assert_eq!(
                import(1, 1)
                    .await?
                    .execute(secret.clone(), true)
                    .await?
                    .affected,
                1
            );
            assert!(
                import(2, 2)
                    .await?
                    .execute(secret.clone(), true)
                    .await
                    .is_err()
            );
            let stale = import(3, 1).await?;
            run(format!("ALTER TABLE {table} ADD COLUMN changed INTEGER")).await?;
            assert!(stale.execute(secret.clone(), true).await.is_err());
            assert_eq!(
                run(format!("SELECT id FROM {table}")).await?.rows,
                vec![vec![Some("1".into())]]
            );
        }
        Ok(())
    }
}
