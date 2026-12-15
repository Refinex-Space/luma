#[cfg(test)]
mod acceptance;
mod definition;
mod mysql;
mod plan;
mod sqlite;
pub use definition::{ReferenceAction, TableEdit};
pub(crate) use plan::Rejected;

use crate::{Engine, Operation, Page};
use anyhow::{Result, bail, ensure};
use sqlparser::{
    ast::{AlterTableOperation, Statement},
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
};
#[cfg(test)]
use sqlx::Executor as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    Primary,
    Unique,
    Foreign,
    Check,
}

#[derive(Clone, Debug, PartialEq)]
enum TableChange {
    Type {
        column: String,
        data_type: String,
    },
    Nullable {
        column: String,
        nullable: bool,
    },
    SetDefault {
        column: String,
        literal: Option<String>,
    },
    AddConstraint {
        kind: ConstraintKind,
        name: String,
        definition: String,
    },
    DropConstraint {
        kind: ConstraintKind,
        name: String,
    },
}

type Records = Vec<Vec<Option<String>>>;

#[derive(Clone, PartialEq)]
pub struct Plan {
    table: String,
    expected: Records,
    reference: Option<(String, Records)>,
    binding: Option<(uuid::Uuid, crate::Source)>,
    statement: String,
    rebuild: Option<sqlite::Rebuild>,
    change: Option<TableChange>,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TablePlan").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(crate) struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Table structure changed. Refresh and preview again")
    }
}

impl std::error::Error for Changed {}

fn check_target(engine: Engine, statement: &str, table: &str) -> Result<()> {
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        _ => bail!("Invalid schema change"),
    };
    let statements = Parser::new(dialect)
        .with_recursion_limit(32)
        .try_with_sql(statement)?
        .parse_statements()?;
    let target = match statements.as_slice() {
        [Statement::AlterTable(alter)]
            if matches!(
                alter.operations.as_slice(),
                [AlterTableOperation::AddColumn { .. }
                    | AlterTableOperation::DropColumn { .. }
                    | AlterTableOperation::RenameColumn { .. }
                    | AlterTableOperation::RenameTable { .. }]
            ) =>
        {
            &alter.name
        }
        [Statement::CreateIndex(index)] => &index.table_name,
        _ => bail!("Invalid schema change"),
    };
    ensure!(
        target.to_string() == super::quote(engine, table)?,
        "Invalid schema change"
    );
    Ok(())
}

impl Page {
    pub fn describes_base_table(&self, engine: Engine, table: &str) -> bool {
        if self.truncated || self.next.is_some() {
            return false;
        }
        let mut column = false;
        let mut regular = false;
        let mut identity = false;
        for row in &self.rows {
            let [Some(kind), Some(name), definition] = row.as_slice() else {
                return false;
            };
            let detail = definition.as_deref().unwrap_or_default();
            match (engine, kind.as_str()) {
                (_, "column") if definition.is_none() => return false,
                (_, "column") => column = true,
                (_, "view") => return false,
                (Engine::Sqlite, "table") => {
                    regular = name == table && detail.starts_with("CREATE TABLE ")
                }
                (Engine::Sqlite, "schema version") => {
                    identity = name == "main" && !detail.is_empty()
                }
                (Engine::Postgres, "relation") => {
                    regular = name == "r";
                    identity = !detail.is_empty();
                }
                (Engine::Mysql | Engine::Mariadb, "engine") => regular = !detail.is_empty(),
                (Engine::Mysql | Engine::Mariadb, "ddl") => {
                    identity = name == table && detail.starts_with("CREATE TABLE ");
                }
                _ => {}
            }
        }
        column && regular && identity
    }
}

impl Plan {
    pub(crate) fn new(
        engine: Engine,
        operation: &Operation,
        table: String,
        expected: Page,
    ) -> Result<Self> {
        let Operation::Query(statement) = operation else {
            bail!("Invalid schema change")
        };
        check_target(engine, statement, &table)?;
        ensure!(expected.describes_base_table(engine, &table), Changed);
        Ok(Self {
            table,
            expected: expected.rows,
            reference: None,
            binding: None,
            statement: statement.clone(),
            rebuild: None,
            change: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Actor, Grant, Request, Session, Source, SqlConsole};
    use uuid::Uuid;
    use zeroize::Zeroizing;

    #[test]
    fn designer_statement_must_target_the_quoted_table() -> Result<()> {
        for engine in [
            Engine::Sqlite,
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mariadb,
        ] {
            let table = "book `and\" title";
            let target = super::super::quote(engine, table)?;
            for statement in [
                format!("CREATE UNIQUE INDEX by_title ON {target} (title)"),
                format!("ALTER TABLE {target} ADD COLUMN price INTEGER"),
                format!("ALTER TABLE {target} RENAME TO library"),
            ] {
                check_target(engine, &statement, table)?;
                assert!(check_target(engine, &statement, "other").is_err());
            }
            assert!(check_target(engine, &format!("DROP TABLE {target}"), table).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn designer_approval_rejects_agent_console_and_identical_replacement() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("design.sqlite");
        let audit = directory.path().join("audit");
        std::fs::File::create_new(&path)?;
        let source = Source {
            id: Uuid::new_v4(),
            name: "Design".into(),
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
        let create = "CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT)";
        other.execute(create).await?;
        let session = Session::new(source, Grant::Data);
        let request = |actor| {
            Request::prepare(
                session.clone(),
                actor,
                Operation::Query(r#"ALTER TABLE "books" DROP COLUMN "title""#.into()),
                audit.clone(),
            )
        };
        let describe = Operation::Describe("books".into());
        let page = super::super::sqlite_description(&mut other, &describe, "books").await?;
        let attach = |request: Request| request.with_schema_change("books".into(), page.clone());
        let agent = Actor::Agent {
            thread: 1,
            call: Uuid::new_v4(),
        };
        assert!(attach(request(agent).await?).is_err());
        assert!(
            attach(request(Actor::User).await?)?
                .execute_console(Zeroizing::default(), true, SqlConsole::default())
                .await
                .is_err()
        );
        let approved = attach(request(Actor::User).await?)?;
        other
            .execute("ALTER TABLE books RENAME TO original")
            .await?;
        other.execute(create).await?;
        let result = approved.execute(Zeroizing::default(), true).await;
        assert!(result.is_err_and(|error| error.is::<Changed>()));
        assert!(std::fs::read_to_string(&audit)?.contains("stale-schema"));
        other.execute("SELECT title FROM books").await?;
        Ok(())
    }
}
