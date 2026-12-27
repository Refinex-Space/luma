use super::{
    Changed, Plan, TableChange, TableEdit,
    definition::{self, entries, identifier},
    mysql, sqlite,
};
use crate::{Engine, Operation, Page, Risk, Session, Source};
use anyhow::{Context as _, Result, bail, ensure};
use sqlx::{Connection as _, Executor as _};

fn alter(engine: Engine, table: &str, page: &Page, change: &TableChange) -> Result<String> {
    let mysql = matches!(engine, Engine::Mysql | Engine::Mariadb);
    let target = identifier(engine, table)?;
    let action = match change {
        TableChange::Type { .. } | TableChange::Nullable { .. } if mysql => {
            mysql::modify(engine, page, change)?
        }
        TableChange::Type { column, data_type } => format!(
            "ALTER COLUMN {} TYPE {data_type}",
            identifier(engine, column)?
        ),
        TableChange::Nullable { column, nullable } => format!(
            "ALTER COLUMN {} {} NOT NULL",
            identifier(engine, column)?,
            if *nullable { "DROP" } else { "SET" }
        ),
        TableChange::SetDefault { column, literal } => {
            let action = literal.as_ref().map_or_else(
                || "DROP DEFAULT".to_owned(),
                |value| format!("SET DEFAULT {value}"),
            );
            format!("ALTER COLUMN {} {action}", identifier(engine, column)?)
        }
        TableChange::AddConstraint { definition, .. } => format!("ADD {definition}"),
        TableChange::DropConstraint { kind, name } if mysql => {
            mysql::drop_constraint(engine, *kind, name)?
        }
        TableChange::DropConstraint { name, .. } => {
            format!("DROP CONSTRAINT {}", identifier(engine, name)?)
        }
    };
    let scope = if mysql { "" } else { "ONLY " };
    Ok(format!("ALTER TABLE {scope}{target} {action}"))
}

impl Session {
    pub fn plan_table_edit(
        &self,
        table: &str,
        page: &Page,
        edit: TableEdit,
        referenced: Option<&Page>,
    ) -> Result<Operation> {
        let source = self.source();
        let engine = source.engine;
        ensure!(
            self.active() && !source.read_only && !source.production && engine.is_sql(),
            "This data source is read-only"
        );
        identifier(engine, table)?;
        ensure!(page.describes_base_table(engine, table), Changed);
        let reference = match &edit {
            TableEdit::Foreign { table: target, .. } => {
                let parent = referenced.context("Select a referenced table")?;
                ensure!(target != table || page.rows == parent.rows, Changed);
                Some((target.clone(), parent.rows.clone()))
            }
            _ => None,
        };
        let change = definition::validate(engine, page, edit, referenced)?;
        if matches!(engine, Engine::Mysql | Engine::Mariadb) {
            for metadata in std::iter::once(page).chain(referenced) {
                ensure!(
                    entries(metadata, "engine")
                        .any(|(_, name)| name.eq_ignore_ascii_case("InnoDB")),
                    "Table design requires InnoDB"
                );
            }
        }
        let (statement, rebuild) = if engine == Engine::Sqlite {
            let rebuild = sqlite::plan(table, page, &change)?;
            (rebuild.preview(), Some(rebuild))
        } else {
            (alter(engine, table, page, &change)?, None)
        };
        ensure!(
            !statement.is_empty() && statement.len() <= 64 * 1024,
            "Invalid schema change"
        );
        Ok(Operation::TableDesign(Box::new(Plan {
            table: table.into(),
            expected: page.rows.clone(),
            binding: Some((self.id, source.clone())),
            reference,
            statement,
            rebuild,
            change: Some(change),
        })))
    }
}

impl Plan {
    pub fn preview(&self) -> &str {
        &self.statement
    }

    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    pub(crate) fn check_source(&self, source: &Source) -> Result<()> {
        ensure!(
            self.binding
                .as_ref()
                .is_some_and(|(_, target)| target == source),
            Changed
        );
        Ok(())
    }

    pub(crate) fn check_session(&self, session: &Session) -> Result<()> {
        self.check_source(session.source())?;
        ensure!(
            session.active()
                && self
                    .binding
                    .as_ref()
                    .is_some_and(|(id, _)| *id == session.id),
            Changed
        );
        Ok(())
    }

    pub(crate) async fn execute(
        &self,
        session: &Session,
        secret: &str,
        operation: &Operation,
    ) -> Result<Page> {
        let source = session.source();
        ensure!(source.risk(operation)? == Risk::Schema, Changed);
        match operation {
            Operation::Query(sql) if self.binding.is_none() && sql == &self.statement => (),
            Operation::TableDesign(_) => self.check_session(session)?,
            _ => bail!(Changed),
        }
        let endpoint = crate::transport::open(source).await?;
        let mut tables = vec![(&self.table, &self.expected)];
        if let Some((name, expected)) = &self.reference
            && name != &self.table
        {
            tables.push((name, expected));
        }
        tables.sort_by_key(|(name, _)| *name);
        macro_rules! verify {
            ($connection:expr,$describe:ident) => {{
                let connection = $connection;
                for (table, expected) in &tables {
                    let description = Operation::Describe((*table).clone());
                    let current = super::super::$describe(&mut *connection, &description, table)
                        .await
                        .map_err(|_| Changed)?;
                    ensure!(
                        !current.truncated && current.next.is_none() && &current.rows == *expected,
                        Changed
                    );
                }
                ensure!(session.active(), Changed);
            }};
        }
        let affected = match source.engine {
            Engine::Sqlite => {
                let mut connection = super::super::open_sqlite(source, true).await?;
                super::super::check_sqlite_target(&mut connection, session).await?;
                if self.rebuild.is_some() {
                    connection.execute("PRAGMA foreign_keys=OFF").await?;
                }
                let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
                verify!(&mut *transaction, sqlite_description);
                super::super::check_sqlite_target(&mut transaction, session).await?;
                let count = if let Some(rebuild) = &self.rebuild {
                    rebuild.execute(&mut transaction, session).await?;
                    0
                } else {
                    sqlx::query(&self.statement)
                        .execute(&mut *transaction)
                        .await?
                        .rows_affected()
                };
                super::super::check_sqlite_target(&mut transaction, session).await?;
                transaction.commit().await?;
                count
            }
            Engine::Postgres => {
                let mut connection =
                    super::super::open_postgres(&endpoint, secret, "Luma Database").await?;
                let mut transaction = connection.begin().await?;
                for (name, _) in &tables {
                    let quoted = identifier(source.engine, name)?;
                    transaction
                        .execute(
                            format!("LOCK TABLE ONLY {quoted} IN ACCESS EXCLUSIVE MODE").as_str(),
                        )
                        .await
                        .map_err(|_| Changed)?;
                    sqlx::query("SELECT 1 FROM pg_catalog.pg_class t JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
                        WHERE t.relname=$1 AND n.nspname=current_schema() AND t.relkind='r'
                        AND pg_catalog.pg_table_is_visible(t.oid) AND NOT t.relispartition
                        AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhparent=t.oid OR i.inhrelid=t.oid)")
                        .bind(name.as_str()).fetch_one(&mut *transaction).await.map_err(|_|Changed)?;
                }
                verify!(&mut *transaction, postgres_description);
                let count = sqlx::query(&self.statement)
                    .execute(&mut *transaction)
                    .await?
                    .rows_affected();
                ensure!(session.active(), Changed);
                transaction.commit().await?;
                count
            }
            Engine::Mysql | Engine::Mariadb => {
                let mut connection = super::super::open_mysql(&endpoint, secret).await?;
                if self.binding.is_some() {
                    mysql::guard(&mut connection, source.engine)
                        .await
                        .map_err(|_| Rejected("The server cannot enforce this constraint"))?;
                }
                verify!(&mut connection, mysql_description);
                let count = sqlx::query(&self.statement)
                    .execute(&mut connection)
                    .await?
                    .rows_affected();
                if let Some(change) = &self.change {
                    let expected = match change {
                        TableChange::AddConstraint { kind, name, .. } => {
                            Some((true, (*kind, name.clone())))
                        }
                        TableChange::DropConstraint { kind, name } => {
                            Some((false, (*kind, name.clone())))
                        }
                        _ => None,
                    };
                    if let Some((present, key)) = expected {
                        let page = super::super::mysql_description(
                            &mut connection,
                            &Operation::Describe(self.table.clone()),
                            &self.table,
                        )
                        .await?;
                        ensure!(
                            !page.truncated
                                && page.table_constraints(source.engine).contains(&key) == present,
                            "Cannot verify schema change"
                        );
                    }
                }
                count
            }
            _ => bail!(Changed),
        };
        Ok(Page {
            affected,
            ..Page::default()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Rejected(pub(super) &'static str);
impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}
impl std::error::Error for Rejected {}
