use super::*;
use crate::{Actor, Grant, Request, Session, Source};
use std::{env, path::PathBuf};
use uuid::Uuid;
use zeroize::Zeroizing;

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
            .exercise()
            .await
            .map_err(|error| error.context(engine.label()))?;
    }
    Ok(())
}
