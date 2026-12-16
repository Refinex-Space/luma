use anyhow::{Result, bail, ensure};
use sqlx::{Connection, Executor};

use super::{quote, validate_identifier};
use crate::{Engine, MAX_CELL, Operation, Page};

const CONFLICT: &str = "Row changed or cannot be edited. Refresh and try again";

pub(super) fn validate(operation: &Operation) -> Result<()> {
    let Operation::Edit {
        object,
        original,
        column,
        value,
    } = operation
    else {
        bail!(CONFLICT)
    };
    validate_identifier(object)?;
    ensure!(!original.is_empty() && original.len() <= 64, CONFLICT);
    ensure!(column.is_some() || value.is_none(), CONFLICT);
    if let Some(column) = column {
        validate_identifier(column)?;
        ensure!(
            original
                .iter()
                .any(|(name, old)| name == column && old != value),
            CONFLICT
        );
    }
    for (name, _) in original {
        validate_identifier(name)?;
    }
    Ok(())
}

// Metadata also gates execution. Hidden/generated columns or unsupported storage
// disable editing of the whole row rather than weakening the compare predicate.
const SQLITE: &str = "SELECT x.name,
    CASE WHEN x.hidden=0 THEN upper(x.type) ELSE '' END, x.pk
    FROM pragma_table_xinfo(?1,'main') AS x
    WHERE EXISTS (SELECT 1 FROM pragma_table_list WHERE schema='main' AND name=?1 AND type='table')
      AND NOT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND tbl_name=?1)
      AND ?1 NOT GLOB 'sqlite_*' ORDER BY x.cid LIMIT 65";

const POSTGRES: &str = "SELECT a.attname::text,
    CASE WHEN a.attgenerated='' AND a.attidentity='' AND typ.typnamespace='pg_catalog'::regnamespace
      THEN CASE WHEN typ.typname='numeric' THEN upper(pg_catalog.format_type(a.atttypid,a.atttypmod))
                ELSE upper(typ.typname::text) END ELSE '' END,
    CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i
      WHERE i.indrelid=t.oid AND i.indisprimary AND i.indisvalid AND a.attnum=ANY(i.indkey))
      THEN 1 ELSE 0 END::bigint
    FROM pg_catalog.pg_class t JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
    JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid
    JOIN pg_catalog.pg_type typ ON typ.oid=a.atttypid
    WHERE t.relname=$1 AND n.nspname=current_schema() AND pg_catalog.pg_table_is_visible(t.oid)
      AND n.nspname NOT IN ('information_schema','pg_catalog')
      AND t.relkind='r' AND NOT t.relispartition AND NOT t.relhassubclass
      AND NOT t.relhasrules AND NOT t.relhastriggers AND a.attnum>0 AND NOT a.attisdropped
    ORDER BY a.attnum LIMIT 65";

const MYSQL: &str = "SELECT CAST(c.COLUMN_NAME AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci,
    CAST(CASE WHEN c.EXTRA IN ('', 'auto_increment')
      THEN UPPER(IF(c.DATA_TYPE IN ('decimal','numeric'), c.COLUMN_TYPE, c.DATA_TYPE))
      ELSE '' END AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci,
    CAST(c.COLUMN_KEY='PRI' AS SIGNED)
    FROM information_schema.COLUMNS c JOIN information_schema.TABLES t
      ON t.TABLE_SCHEMA=c.TABLE_SCHEMA AND t.TABLE_NAME=c.TABLE_NAME
    WHERE c.TABLE_SCHEMA=DATABASE() AND c.TABLE_NAME=? AND t.TABLE_TYPE='BASE TABLE' AND t.ENGINE='InnoDB'
      AND NOT EXISTS (SELECT 1 FROM information_schema.TRIGGERS tr
        WHERE tr.TRIGGER_SCHEMA=c.TABLE_SCHEMA AND tr.EVENT_OBJECT_TABLE=c.TABLE_NAME)
      AND NOT EXISTS (SELECT 1 FROM information_schema.REFERENTIAL_CONSTRAINTS f
        WHERE f.UNIQUE_CONSTRAINT_SCHEMA=c.TABLE_SCHEMA AND f.REFERENCED_TABLE_NAME=c.TABLE_NAME
          AND (f.DELETE_RULE IN ('CASCADE', 'SET NULL') OR f.UPDATE_RULE IN ('CASCADE', 'SET NULL')))
    ORDER BY c.ORDINAL_POSITION LIMIT 65";

#[derive(Clone, Copy)]
enum Kind {
    Integer,
    Text,
    Decimal(Decimal),
}

#[derive(Clone, Copy)]
struct Decimal {
    precision: usize,
    scale: usize,
    unsigned: bool,
}

impl Decimal {
    fn parse(engine: Engine, declaration: &str) -> Option<Self> {
        let unsigned = declaration.ends_with(" UNSIGNED");
        let (definition, limit) = match engine {
            Engine::Postgres if !unsigned => (declaration.strip_prefix("NUMERIC(")?, 1000),
            Engine::Mysql | Engine::Mariadb => (
                declaration
                    .strip_suffix(" UNSIGNED")
                    .unwrap_or(declaration)
                    .strip_prefix("DECIMAL(")?,
                65,
            ),
            // SQLite's declared NUMERIC type does not guarantee exact decimal storage.
            _ => return None,
        };
        let (precision, scale) = definition.strip_suffix(')')?.split_once(',')?;
        let precision = precision.parse::<usize>().ok()?;
        let scale = scale.parse::<usize>().ok()?;
        if !(1..=limit).contains(&precision) || scale > precision {
            return None;
        }
        Some(Self {
            precision,
            scale,
            unsigned,
        })
    }

    fn accepts(self, text: &str) -> bool {
        let negative = text.starts_with('-');
        let digits = text.strip_prefix('-').unwrap_or(text);
        let (whole, fraction) = match digits.split_once('.') {
            Some((_, "")) => return false,
            Some(parts) => parts,
            None => (digits, ""),
        };
        !whole.is_empty()
            && (whole == "0"
                || !whole.starts_with('0') && whole.len() <= self.precision - self.scale)
            && fraction.len() <= self.scale
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit())
            && !(negative
                && (self.unsigned || whole == "0" && fraction.bytes().all(|byte| byte == b'0')))
    }
}

struct Field {
    name: String,
    kind: Kind,
    primary: bool,
}

impl Field {
    fn accepts(&self, value: Option<&str>) -> bool {
        let Some(text) = value else {
            return !self.primary;
        };
        match self.kind {
            Kind::Integer => text
                .parse::<i64>()
                .is_ok_and(|number| number.to_string() == text),
            Kind::Text => {
                text.len() <= MAX_CELL && !text.contains('\0') && !text.starts_with("BLOB (")
            }
            Kind::Decimal(decimal) => decimal.accepts(text),
        }
    }
}

pub(super) struct Schema(Vec<Field>);

impl Schema {
    fn from_columns(engine: Engine, columns: Vec<(String, String, i64)>) -> Option<Self> {
        if columns.len() > 64 || !columns.iter().any(|(_, _, key)| *key > 0) {
            return None;
        }
        let mut fields = Vec::with_capacity(columns.len());
        for (name, kind, key) in columns {
            validate_identifier(&name).ok()?;
            let kind = match kind.as_str() {
                "INTEGER" | "INT" | "INT2" | "INT4" | "INT8" | "BIGINT" | "SMALLINT"
                | "TINYINT" | "MEDIUMINT" => Kind::Integer,
                "TEXT" | "VARCHAR" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" => Kind::Text,
                declaration => Kind::Decimal(Decimal::parse(engine, declaration)?),
            };
            fields.push(Field {
                name,
                kind,
                primary: key > 0,
            });
        }
        Some(Self(fields))
    }

    pub(super) fn editable(&self, page: &Page) -> bool {
        !page.rows.is_empty()
            && !page.truncated
            && self
                .0
                .iter()
                .map(|field| &field.name)
                .eq(page.columns.iter())
            && page.rows.iter().all(|row| {
                row.len() == self.0.len()
                    && self
                        .0
                        .iter()
                        .zip(row)
                        .all(|(field, value)| field.accepts(value.as_deref()))
            })
    }
}

pub(super) async fn sqlite(
    connection: &mut sqlx::SqliteConnection,
    object: &str,
) -> Result<Option<Schema>> {
    Ok(Schema::from_columns(
        Engine::Sqlite,
        sqlx::query_as(SQLITE)
            .bind(object)
            .fetch_all(connection)
            .await?,
    ))
}

pub(super) async fn postgres(
    connection: &mut sqlx::PgConnection,
    object: &str,
) -> Result<Option<Schema>> {
    Ok(Schema::from_columns(
        Engine::Postgres,
        sqlx::query_as(POSTGRES)
            .bind(object)
            .fetch_all(connection)
            .await?,
    ))
}

pub(super) async fn mysql(
    connection: &mut sqlx::MySqlConnection,
    object: &str,
) -> Result<Option<Schema>> {
    if !super::mysql_can_inspect_triggers(connection, object).await? {
        return Ok(None);
    }
    Ok(Schema::from_columns(
        Engine::Mysql,
        sqlx::query_as(MYSQL)
            .bind(object)
            .fetch_all(connection)
            .await?,
    ))
}

struct Command<'a> {
    sql: String,
    arguments: Vec<Option<&'a str>>,
}

impl<'a> Command<'a> {
    fn bind(&mut self, engine: Engine, field: &Field, value: Option<&'a str>) -> String {
        self.arguments.push(value);
        match (engine, field.kind) {
            (Engine::Postgres, Kind::Integer) => {
                format!("CAST(${}::text AS BIGINT)", self.arguments.len())
            }
            (Engine::Postgres, Kind::Text) => format!("${}::text", self.arguments.len()),
            (Engine::Postgres, Kind::Decimal(_)) => format!(
                "CAST(${}::text AS pg_catalog.numeric)",
                self.arguments.len()
            ),
            (Engine::Sqlite, Kind::Integer) => "CAST(? AS INTEGER)".into(),
            (Engine::Mysql | Engine::Mariadb, Kind::Integer) => "CAST(? AS SIGNED)".into(),
            // A DECIMAL compared directly to a string can be coerced to DOUBLE. Both
            // predicates and assignments must use the exact, previously checked scale.
            (Engine::Mysql | Engine::Mariadb, Kind::Decimal(decimal)) => format!(
                "CAST(? AS DECIMAL({},{}))",
                decimal.precision, decimal.scale
            ),
            _ => "?".into(),
        }
    }

    fn build(
        engine: Engine,
        schema: &Schema,
        operation: &'a Operation,
        verify: bool,
    ) -> Result<Self> {
        let Operation::Edit {
            object,
            original,
            column,
            value,
        } = operation
        else {
            bail!(CONFLICT)
        };
        ensure!(
            schema
                .0
                .iter()
                .map(|field| &field.name)
                .eq(original.iter().map(|(name, _)| name)),
            CONFLICT
        );
        let table = quote(engine, object)?;
        let mut command = Self {
            sql: String::new(),
            arguments: Vec::new(),
        };
        command.sql = if verify {
            format!("SELECT 1 FROM {table}")
        } else if let Some(name) = column {
            let field = schema
                .0
                .iter()
                .find(|field| &field.name == name)
                .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
            ensure!(field.accepts(value.as_deref()), CONFLICT);
            let binding = command.bind(engine, field, value.as_deref());
            // A table-level ON CONFLICT REPLACE can delete another row without
            // incrementing SQLite's change counter. Override it for grid edits.
            let verb = if engine == Engine::Sqlite {
                "UPDATE OR ABORT"
            } else {
                "UPDATE"
            };
            format!("{verb} {table} SET {} = {binding}", quote(engine, name)?)
        } else {
            format!("DELETE FROM {table}")
        };
        let mut predicates = Vec::new();
        for (field, (name, old)) in schema.0.iter().zip(original) {
            let expected = if verify && column.as_ref() == Some(name) {
                value
            } else {
                old
            };
            ensure!(field.accepts(expected.as_deref()), CONFLICT);
            let identifier = quote(engine, name)?;
            let Some(text) = expected else {
                predicates.push(format!("{identifier} IS NULL"));
                continue;
            };
            let argument = command.bind(engine, field, Some(text));
            // Default collations can ignore case or trailing spaces. SQLite can also
            // store values of different storage classes in one declared column.
            predicates.push(match (engine, field.kind) {
                (Engine::Sqlite, Kind::Text) => format!(
                    "typeof({identifier})='text' AND {identifier} COLLATE BINARY = {argument}"
                ),
                (Engine::Sqlite, Kind::Integer) => {
                    format!("typeof({identifier})='integer' AND {identifier} = {argument}")
                }
                (Engine::Postgres, Kind::Text) => {
                    format!("{identifier}::text COLLATE \"C\" = {argument}")
                }
                (Engine::Mysql | Engine::Mariadb, Kind::Text) => {
                    // The wire value is UTF-8 even when the column uses a legacy charset.
                    format!("CAST(CONVERT({identifier} USING utf8mb4) AS BINARY) = CAST({argument} AS BINARY)")
                }
                _ => format!("{identifier} = {argument}"),
            });
        }
        command.sql.push_str(" WHERE ");
        command.sql.push_str(&predicates.join(" AND "));
        Ok(command)
    }
}

macro_rules! apply {
    ($transaction:ident, $engine:expr, $schema:ident, $operation:ident, $object:ident) => {{
        let Some(schema) = $schema(&mut $transaction, $object).await? else {
            $transaction.rollback().await?;
            bail!(CONFLICT)
        };
        let update = Command::build($engine, &schema, $operation, false)?;
        let mut query = sqlx::query(&update.sql);
        for arg in update.arguments {
            query = query.bind(arg);
        }
        let affected = match query.execute(&mut *$transaction).await {
            Ok(result) => result.rows_affected(),
            Err(sqlx::Error::Database(_)) => {
                $transaction.rollback().await?;
                bail!(CONFLICT)
            }
            Err(error) => return Err(error.into()),
        };
        if affected != 1 {
            $transaction.rollback().await?;
            bail!(CONFLICT)
        }
        if matches!(
            $operation,
            Operation::Edit {
                column: Some(_),
                ..
            }
        ) {
            let check = Command::build($engine, &schema, $operation, true)?;
            let mut verify = sqlx::query(&check.sql);
            for arg in check.arguments {
                verify = verify.bind(arg);
            }
            if verify.fetch_optional(&mut *$transaction).await?.is_none() {
                $transaction.rollback().await?;
                bail!(CONFLICT)
            }
        }
    }};
}

pub(super) async fn apply_sqlite(
    connection: &mut sqlx::SqliteConnection,
    object: &str,
    operation: &Operation,
) -> Result<()> {
    let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
    apply!(transaction, Engine::Sqlite, sqlite, operation, object);
    let changed: i64 = sqlx::query_scalar("SELECT total_changes()")
        .fetch_one(&mut *transaction)
        .await?;
    if changed != 1 {
        transaction.rollback().await?;
        bail!(CONFLICT)
    }
    transaction.commit().await?;
    Ok(())
}

pub(super) async fn apply_postgres(
    connection: &mut sqlx::PgConnection,
    object: &str,
    operation: &Operation,
) -> Result<()> {
    let mut transaction = connection.begin().await?;
    let lock = format!(
        "LOCK TABLE ONLY {} IN ROW EXCLUSIVE MODE",
        quote(Engine::Postgres, object)?
    );
    transaction.execute(lock.as_str()).await?;
    apply!(transaction, Engine::Postgres, postgres, operation, object);
    transaction.commit().await?;
    Ok(())
}

pub(super) async fn apply_mysql(
    connection: &mut sqlx::MySqlConnection,
    object: &str,
    operation: &Operation,
) -> Result<()> {
    let mut transaction = connection.begin().await?;
    // Pin the table definition before checking the transactional engine.
    let lock = format!(
        "SELECT * FROM {} WHERE FALSE",
        quote(Engine::Mysql, object)?
    );
    transaction.execute(lock.as_str()).await?;
    apply!(transaction, Engine::Mysql, mysql, operation, object);
    transaction.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
