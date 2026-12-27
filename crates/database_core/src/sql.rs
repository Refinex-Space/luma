pub mod admin;
pub mod completion;
pub(crate) mod console;
pub mod dump;
pub(crate) mod edit;
pub(crate) mod export;
pub(crate) mod import;
pub mod language;
mod policy;
pub(crate) mod routine;
pub(crate) mod schema_change;
pub(crate) mod search;
pub(crate) mod table_view;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use futures::{TryStreamExt, stream::BoxStream};
use sqlx::{
    Column, ConnectOptions, Executor, Row, Statement, TypeInfo, ValueRef,
    mysql::{MySqlConnectOptions, MySqlRow, MySqlSslMode},
    postgres::{PgConnectOptions, PgRow, PgSslMode},
    sqlite::{SqliteConnectOptions, SqliteRow},
};

use crate::{Engine, MAX_BYTES, MAX_CELL, MAX_ROWS, Operation, Page, Risk, Source, TlsMode};

pub(super) fn classify(source: &Source, operation: &Operation) -> Result<Risk> {
    match operation {
        Operation::Test
        | Operation::Catalog { .. }
        | Operation::Routines
        | Operation::Routine(_)
        | Operation::RoutineUses(_) => Ok(Risk::Metadata),
        Operation::Search { cursor, .. } | Operation::SearchObjects { cursor, .. } => {
            ensure!(
                !matches!(operation, Operation::Search { regex: true, .. }),
                "Regular expressions require Redis"
            );
            ensure!(
                i64::try_from(*cursor).is_ok(),
                "Invalid or oversized request"
            );
            Ok(Risk::Metadata)
        }
        Operation::RoutineSignature { name, kind } => {
            routine::check_target(source, name, kind)?;
            Ok(Risk::Metadata)
        }
        Operation::TableDesign(plan) => {
            plan.check_source(source)?;
            Ok(Risk::Schema)
        }
        Operation::CallRoutine(call) => {
            call.check_source(source)?;
            Ok(Risk::Write)
        }
        Operation::Describe(name) | Operation::Browse { object: name, .. } => {
            validate_identifier(name)?;
            Ok(if matches!(operation, Operation::Describe(_)) {
                Risk::Metadata
            } else {
                Risk::Read
            })
        }
        Operation::Query(sql) => policy::classify(source.engine, sql),
        Operation::EditBatch(batch) => {
            ensure!(batch.engine() == source.engine, "Invalid edit");
            Ok(Risk::Write)
        }
        Operation::Edit { .. } => {
            edit::validate(operation)?;
            Ok(Risk::Write)
        }
    }
}

fn validate_identifier(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control),
        "Invalid database object name"
    );
    Ok(())
}

fn quote(engine: Engine, name: &str) -> Result<String> {
    validate_identifier(name)?;
    let delimiter = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    Ok(format!(
        "{delimiter}{}{delimiter}",
        name.replace(delimiter, &format!("{delimiter}{delimiter}"))
    ))
}

const SQLITE_CATALOG: &str = "SELECT name, type FROM main.sqlite_schema
    WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*'
    AND instr(lower(name), lower(?1)) > 0 ORDER BY name";
const POSTGRES_CATALOG: &str = "SELECT table_name::text AS name, table_type::text AS type
    FROM information_schema.tables WHERE table_schema = current_schema()
    AND strpos(lower(table_name), lower($1)) > 0 ORDER BY table_name";
const MYSQL_CATALOG: &str = "SELECT TABLE_NAME AS name, TABLE_TYPE AS type
    FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()
    AND LOCATE(LOWER(?), LOWER(TABLE_NAME)) > 0 ORDER BY TABLE_NAME";
const MYSQL_DATABASES: &str = "SELECT SCHEMA_NAME AS name, 'DATABASE' AS type
    FROM information_schema.SCHEMATA
    WHERE LOCATE(LOWER(?), LOWER(SCHEMA_NAME)) > 0 ORDER BY SCHEMA_NAME";

const SQLITE_COLUMNS: &str = "SELECT 'column' AS kind, name, type ||
    CASE WHEN [notnull] THEN ' NOT NULL' ELSE '' END ||
    CASE WHEN pk > 0 THEN ' PRIMARY KEY' ELSE '' END AS definition
    FROM pragma_table_xinfo(?1)
    UNION ALL SELECT 'index', name, coalesce(sql, 'UNIQUE') FROM main.sqlite_schema
      WHERE type='index' AND tbl_name=?1
    UNION ALL SELECT 'foreign key', [from], [table] || '.' || [to] FROM pragma_foreign_key_list(?1)
    UNION ALL SELECT type, name, sql FROM main.sqlite_schema
      WHERE type IN ('table', 'view', 'trigger') AND tbl_name=?1
    UNION ALL SELECT 'unique key', 'pk', pk || ':' || name FROM pragma_table_info(?1) WHERE pk>0
    UNION ALL SELECT 'unique key', 'unique:' || l.name, (i.seqno+1) || ':' || i.name
      FROM pragma_index_list(?1) l, pragma_index_info(l.name) i
      WHERE l.[unique]=1 AND l.partial=0 AND l.origin!='pk'
        AND NOT EXISTS (SELECT 1 FROM pragma_index_info(l.name) WHERE name IS NULL)
    UNION ALL SELECT 'default', name, dflt_value FROM pragma_table_info(?1) WHERE dflt_value IS NOT NULL
    UNION ALL SELECT 'schema version', 'main', CAST(schema_version AS TEXT)
      FROM pragma_schema_version
      WHERE EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)";
const POSTGRES_COLUMNS: &str = "SELECT 'column' AS kind, a.attname::text AS name,
    pg_catalog.format_type(a.atttypid, a.atttypmod) ||
    CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END AS definition
    FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class t ON a.attrelid=t.oid
    JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
    WHERE t.relname=$1 AND n.nspname=current_schema() AND a.attnum>0 AND NOT a.attisdropped
    UNION ALL SELECT 'index', indexname::text, indexdef FROM pg_catalog.pg_indexes
      WHERE schemaname=current_schema() AND tablename=$1
    UNION ALL SELECT 'constraint', c.conname::text, pg_catalog.pg_get_constraintdef(c.oid)
      FROM pg_catalog.pg_constraint c JOIN pg_catalog.pg_class t ON t.oid=c.conrelid
      JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      WHERE t.relname=$1 AND n.nspname=current_schema()
    UNION ALL SELECT 'unique key', c.conname::text, k.seq::text || ':' || a.attname
      FROM pg_catalog.pg_constraint c JOIN pg_catalog.pg_class t ON t.oid=c.conrelid
      JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(num,seq)
      JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.num
      WHERE t.relname=$1 AND n.nspname=current_schema() AND c.contype IN ('p','u') AND NOT c.condeferrable
    UNION ALL SELECT 'default', a.attname::text, pg_catalog.pg_get_expr(d.adbin, d.adrelid)
      FROM pg_catalog.pg_attrdef d JOIN pg_catalog.pg_class t ON t.oid=d.adrelid
      JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=d.adnum
      WHERE t.relname=$1 AND n.nspname=current_schema()
    UNION ALL SELECT 'foreign key', local_column.attname::text, target.relname || '.' || remote_column.attname
      FROM pg_catalog.pg_constraint c
      JOIN pg_catalog.pg_class src ON src.oid=c.conrelid
      JOIN pg_catalog.pg_namespace ns ON ns.oid=src.relnamespace
      JOIN pg_catalog.pg_class target ON target.oid=c.confrelid AND target.relnamespace=src.relnamespace
      CROSS JOIN LATERAL unnest(c.conkey,c.confkey) AS keys(local_number,remote_number)
      JOIN pg_catalog.pg_attribute local_column ON local_column.attrelid=src.oid AND local_column.attnum=keys.local_number
      JOIN pg_catalog.pg_attribute remote_column ON remote_column.attrelid=target.oid AND remote_column.attnum=keys.remote_number
      WHERE c.contype='f' AND ns.nspname=current_schema() AND src.relname=$1
        AND target.relname NOT LIKE '%.%' AND remote_column.attname NOT LIKE '%.%'
    UNION ALL SELECT 'view', table_name::text, view_definition::text FROM information_schema.views
      WHERE table_schema=current_schema() AND table_name=$1
    UNION ALL SELECT 'trigger', tr.tgname::text, pg_catalog.pg_get_triggerdef(tr.oid)
      FROM pg_catalog.pg_trigger tr JOIN pg_catalog.pg_class t ON t.oid=tr.tgrelid
      JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      WHERE NOT tr.tgisinternal AND t.relname=$1 AND n.nspname=current_schema()
    UNION ALL SELECT 'relation', t.relkind::text, t.oid::text || ':' ||
      pg_catalog.md5(coalesce((SELECT pg_catalog.string_agg(d.adbin::text, ',' ORDER BY d.adnum)
          FROM pg_catalog.pg_attrdef d WHERE d.adrelid=t.oid), ''))
      FROM pg_catalog.pg_class t JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      WHERE t.relname=$1 AND n.nspname=current_schema()
    UNION ALL SELECT 'column comment', a.attname::text, d.description
      FROM pg_catalog.pg_description d JOIN pg_catalog.pg_attribute a
        ON d.objoid=a.attrelid AND d.objsubid=a.attnum
      JOIN pg_catalog.pg_class t ON t.oid=a.attrelid
      JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
      WHERE d.classoid='pg_catalog.pg_class'::regclass AND d.description<>''
        AND t.relname=$1 AND n.nspname=current_schema() AND a.attnum>0 AND NOT a.attisdropped";
const MYSQL_COLUMNS: &str = "SELECT kind, name, definition FROM (
    SELECT 'column' AS kind, COLUMN_NAME AS name,
    CONCAT(COLUMN_TYPE, IF(IS_NULLABLE = 'NO', ' NOT NULL', ''), IF(COLUMN_KEY='PRI', ' PRIMARY KEY', '')) AS definition, 1 AS section_id, ORDINAL_POSITION AS entry_id
    FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?
    UNION ALL SELECT 'index', INDEX_NAME, CONCAT(SEQ_IN_INDEX, ': ', COLUMN_NAME), 2, SEQ_IN_INDEX
      FROM information_schema.STATISTICS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?
    UNION ALL SELECT 'foreign key', COLUMN_NAME, CONCAT(REFERENCED_TABLE_NAME, '.', REFERENCED_COLUMN_NAME), 3, ORDINAL_POSITION
      FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?
      AND REFERENCED_TABLE_SCHEMA=DATABASE() AND REFERENCED_TABLE_NAME NOT LIKE '%.%'
      AND REFERENCED_COLUMN_NAME NOT LIKE '%.%'
    UNION ALL SELECT 'engine', CONCAT('engine ', COALESCE(CAST(CREATE_TIME AS CHAR), '')), ENGINE, 4, 0
      FROM information_schema.TABLES
      WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND TABLE_TYPE='BASE TABLE'
    UNION ALL SELECT 'trigger', TRIGGER_NAME, ACTION_STATEMENT, 5, 0 FROM information_schema.TRIGGERS
      WHERE TRIGGER_SCHEMA=DATABASE() AND EVENT_OBJECT_TABLE=?
    UNION ALL SELECT 'constraint', CONSTRAINT_NAME, CONSTRAINT_TYPE, 6, 0 FROM information_schema.TABLE_CONSTRAINTS
      WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?
    UNION ALL SELECT 'unique key', INDEX_NAME, CONCAT(SEQ_IN_INDEX, ':', COLUMN_NAME), 7, SEQ_IN_INDEX
      FROM information_schema.STATISTICS s WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND NON_UNIQUE=0
      AND NOT EXISTS (SELECT 1 FROM information_schema.STATISTICS part
         WHERE part.TABLE_SCHEMA=s.TABLE_SCHEMA AND part.TABLE_NAME=s.TABLE_NAME AND part.INDEX_NAME=s.INDEX_NAME
           AND (part.SUB_PART IS NOT NULL OR part.COLUMN_NAME IS NULL))
    UNION ALL SELECT 'default', COLUMN_NAME, COLUMN_DEFAULT, 8, ORDINAL_POSITION FROM information_schema.COLUMNS
      WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND COLUMN_DEFAULT IS NOT NULL
    UNION ALL SELECT 'version', 'server', VERSION(), 9, 0
    UNION ALL SELECT 'column comment', COLUMN_NAME, COLUMN_COMMENT, 10, ORDINAL_POSITION
      FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?
        AND COLUMN_COMMENT<>''
    ) AS descriptors ORDER BY section_id, entry_id, name";

const SQLITE_KEYS: &str = "SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk LIMIT 64";
const POSTGRES_KEYS: &str = "SELECT k.column_name::text FROM information_schema.key_column_usage k
    JOIN information_schema.table_constraints c USING (constraint_catalog,constraint_schema,constraint_name,table_schema,table_name)
    WHERE c.constraint_type='PRIMARY KEY' AND k.table_schema=current_schema() AND k.table_name=$1
    ORDER BY k.ordinal_position LIMIT 64";
const MYSQL_KEYS: &str = "SELECT CAST(COLUMN_NAME AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci FROM information_schema.STATISTICS
    WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND INDEX_NAME='PRIMARY' ORDER BY SEQ_IN_INDEX LIMIT 64";

fn browse(engine: Engine, object: &str, keys: Vec<String>, offset: u64) -> Result<String> {
    let order = keys
        .iter()
        .map(|key| quote(engine, key))
        .collect::<Result<Vec<_>>>()?;
    let order = if order.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order.join(", "))
    };
    Ok(format!(
        "SELECT * FROM {}{order} LIMIT {} OFFSET {offset}",
        quote(engine, object)?,
        MAX_ROWS + 1
    ))
}

fn catalog(sql: &str, cursor: u64) -> String {
    format!("{sql} LIMIT {} OFFSET {cursor}", MAX_ROWS + 1)
}

fn display_bytes(value: &[u8], binary: bool) -> String {
    if !binary && let Ok(text) = std::str::from_utf8(value) {
        return text
            .get(..text.ceil_char_boundary(MAX_CELL + 1))
            .unwrap_or(text)
            .to_owned();
    }
    use std::fmt::Write;
    let mut result = format!("BLOB ({} bytes) 0x", value.len());
    for byte in value.iter().take(64) {
        if write!(result, "{byte:02x}").is_err() {
            break;
        }
    }
    if value.len() > 64 {
        result.push('…');
    }
    result
}

fn sqlite_cell(row: &SqliteRow, index: usize) -> Result<String> {
    let raw = row.try_get_raw(index)?;
    Ok(match raw.type_info().name() {
        "INTEGER" => row.try_get::<i64, _>(index)?.to_string(),
        "REAL" => format!("{:?}", row.try_get::<f64, _>(index)?),
        kind => display_bytes(row.try_get_unchecked::<&[u8], _>(index)?, kind == "BLOB"),
    })
}

// MySQL 8 uses binary collations for some information_schema names. SQLx reports
// VARBINARY for those columns even though our catalog queries select only text.
fn mysql_metadata_cell(row: &MySqlRow, index: usize) -> Result<String> {
    Ok(display_bytes(
        row.try_get_unchecked::<&[u8], _>(index)?,
        false,
    ))
}

fn mysql_cell(row: &MySqlRow, index: usize) -> Result<String> {
    let raw = row.try_get_raw(index)?;
    let kind = raw.type_info();
    Ok(display_bytes(
        row.try_get_unchecked::<&[u8], _>(index)?,
        is_binary(kind.name()),
    ))
}

fn is_binary(kind: &str) -> bool {
    kind.ends_with("BLOB")
        || matches!(
            kind,
            "BINARY" | "VARBINARY" | "BIT" | "VARBIT" | "GEOMETRY" | "BYTEA"
        )
}

fn is_numeric(kind: &str) -> bool {
    matches!(
        kind.strip_suffix(" UNSIGNED").unwrap_or(kind),
        "TINYINT"
            | "SMALLINT"
            | "MEDIUMINT"
            | "INT"
            | "BIGINT"
            | "INTEGER"
            | "INT2"
            | "INT4"
            | "INT8"
            | "NUMERIC"
            | "DECIMAL"
            | "DOUBLE"
            | "FLOAT"
            | "FLOAT4"
            | "FLOAT8"
            | "REAL"
            | "BOOLEAN"
    )
}

fn postgres_cell(row: &PgRow, index: usize) -> Result<String> {
    Ok(display_bytes(
        row.try_get_raw(index)?
            .as_bytes()
            .map_err(sqlx::Error::Decode)?,
        false,
    ))
}

fn headers<C: Column>(columns: &[C]) -> Result<Vec<String>> {
    ensure!(
        columns.len() <= 512
            && columns
                .iter()
                .map(|column| column.name().len())
                .sum::<usize>()
                <= MAX_CELL,
        "Result columns exceed limit"
    );
    Ok(columns
        .iter()
        .map(|column| column.name().to_string())
        .collect())
}

async fn collect<R: Row>(
    stream: BoxStream<'_, sqlx::Result<R>>,
    operation: &Operation,
    columns: Vec<String>,
    cell: fn(&R, usize) -> Result<String>,
) -> Result<Page>
where
    usize: sqlx::ColumnIndex<R>,
{
    collect_page(stream, operation, columns, cell, MAX_ROWS, false).await
}

async fn collect_page<R: Row>(
    mut stream: BoxStream<'_, sqlx::Result<R>>,
    operation: &Operation,
    columns: Vec<String>,
    cell: fn(&R, usize) -> Result<String>,
    page_size: usize,
    console_page: bool,
) -> Result<Page>
where
    usize: sqlx::ColumnIndex<R>,
{
    let mut page = Page {
        columns,
        ..Page::default()
    };
    while let Some(row) = stream.try_next().await? {
        if page.rows.len() == page_size {
            match operation {
                Operation::Browse { offset, .. } => {
                    page.next = offset.checked_add(page.rows.len() as u64)
                }
                Operation::Query(_) if console_page => page.next = Some(page.rows.len() as u64),
                _ => {}
            }
            if page.next.is_some() {
                break;
            }
        }
        if page.rows.is_empty() {
            page.columns = headers(row.columns())?;
        }
        ensure!(row.len() == page.columns.len(), "Column count changed");
        let mut values = Vec::with_capacity(row.len());
        let mut numeric = Vec::new();
        let mut binary = Vec::new();
        let retain_types = matches!(operation, Operation::Query(_) | Operation::Browse { .. });
        let mut bytes = 0usize;
        for index in 0..row.len() {
            let raw = row.try_get_raw(index)?;
            if retain_types {
                let kind = raw.type_info();
                numeric.push(!raw.is_null() && is_numeric(kind.name()));
                binary.push(!raw.is_null() && is_binary(kind.name()));
            }
            let value = if raw.is_null() {
                None
            } else {
                Some(cell(&row, index)?)
            };
            bytes += value.as_ref().map_or(0, String::len);
            ensure!(bytes <= MAX_BYTES, "Row exceeds result limit");
            values.push(value);
        }
        let clipped = page.truncated;
        if !page.push(values) {
            let offset = match operation {
                Operation::Browse { offset, .. } => Some(*offset),
                Operation::Query(_) if console_page => Some(0),
                Operation::Catalog { cursor, .. }
                | Operation::Search { cursor, .. }
                | Operation::SearchObjects { cursor, .. } => Some(*cursor),
                _ => None,
            };
            if !page.rows.is_empty() {
                page.next = offset.and_then(|cursor| cursor.checked_add(page.rows.len() as u64));
                // A subsequent page preserves all rows. Only clipped values in this page
                // prevent a lossless compare-and-set.
                if page.next.is_some() {
                    page.truncated = clipped;
                }
            }
            break;
        }
        if retain_types {
            page.numeric_cells.push(numeric);
            page.binary_cells.push(binary);
        }
    }
    if matches!(operation, Operation::RoutineUses(_)) {
        let total = page.rows.len();
        page.rows
            .retain(|row| row.get(2).is_some_and(Option::is_some));
        page.truncated |= total != page.rows.len();
    }
    if matches!(operation, Operation::Describe(_)) {
        ensure!(!page.rows.is_empty(), "Object does not exist");
    }
    Ok(page)
}

async fn sqlite_description(
    connection: &mut sqlx::SqliteConnection,
    operation: &Operation,
    name: &str,
) -> Result<Page> {
    let rows = sqlx::query(SQLITE_COLUMNS).bind(name).fetch(connection);
    collect(rows, operation, Vec::new(), sqlite_cell).await
}

async fn postgres_description(
    connection: &mut sqlx::PgConnection,
    operation: &Operation,
    name: &str,
) -> Result<Page> {
    let rows = sqlx::query(POSTGRES_COLUMNS).bind(name).fetch(connection);
    collect(rows, operation, Vec::new(), postgres_cell).await
}

// Without TRIGGER privileges, information_schema.TRIGGERS silently hides rows.
async fn mysql_can_inspect_triggers(
    connection: &mut sqlx::MySqlConnection,
    object: &str,
) -> Result<bool> {
    let grant = sqlx::query_scalar::<_,i64>(
        "SELECT CAST(direct_grant AS SIGNED) FROM (
            SELECT GRANTEE, 0 AS direct_grant FROM information_schema.USER_PRIVILEGES
              WHERE PRIVILEGE_TYPE='TRIGGER'
            UNION ALL SELECT GRANTEE, 1 FROM information_schema.SCHEMA_PRIVILEGES
              WHERE PRIVILEGE_TYPE='TRIGGER' AND BINARY TABLE_SCHEMA=BINARY DATABASE()
            UNION ALL SELECT GRANTEE, 1 FROM information_schema.TABLE_PRIVILEGES
              WHERE PRIVILEGE_TYPE='TRIGGER' AND BINARY TABLE_SCHEMA=BINARY DATABASE()
              AND BINARY TABLE_NAME=BINARY ?
         ) trigger_grants
         WHERE BINARY GRANTEE=BINARY CONCAT(QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))
         ORDER BY direct_grant DESC LIMIT 1",
    )
    .bind(object)
    .fetch_optional(&mut *connection)
    .await?;
    match grant {
        Some(1) => Ok(true),
        Some(0) => {
            // Global TRIGGER can be withheld from a particular schema on MySQL 8.
            let mode = connection
                .fetch_optional("SHOW GLOBAL VARIABLES LIKE 'partial_revokes'")
                .await?;
            Ok(mode.is_none_or(|row| {
                row.try_get_unchecked::<&str, _>(1)
                    .is_ok_and(|value| value.eq_ignore_ascii_case("OFF"))
            }))
        }
        _ => Ok(false),
    }
}

async fn mysql_description(
    connection: &mut sqlx::MySqlConnection,
    operation: &Operation,
    name: &str,
) -> Result<Page> {
    let rows = sqlx::query(MYSQL_COLUMNS)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .bind(name)
        .fetch(&mut *connection);
    let mut page = collect(rows, operation, Vec::new(), mysql_metadata_cell).await?;
    let show = format!("SHOW CREATE TABLE {}", quote(Engine::Mysql, name)?);
    let definition = match connection.fetch_one(show.as_str()).await {
        Ok(row) => mysql_metadata_cell(&row, 1)?,
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42000") => {
            // SELECT on a view does not imply SHOW VIEW permission.
            return Ok(page);
        }
        Err(error) => return Err(error.into()),
    };
    page.push(vec![
        Some("ddl".into()),
        Some(name.into()),
        Some(definition),
    ]);
    Ok(page)
}

// SQLx uses a different arguments type for each driver.
// Prepare reads first to verify a single statement and get empty-result headers. Fetch in text
// format to preserve exact DECIMAL, date/time, JSON and database-specific representations.
macro_rules! run_sql {
    ($connection:ident, $source:ident, $operation:ident, $risk:ident, $view:ident, $session:ident, $cell:ident, $metadata:ident,
      $test:literal, $catalog:ident, $description:ident, $keys:ident, $schema:ident, $edit:ident) => {{
        let mut plan = None;
        let sql = match $operation {
            Operation::Test => $test.to_string(),
            Operation::TableDesign(_) => bail!("Invalid schema change"),
            Operation::Routines
            | Operation::Routine(_)
            | Operation::RoutineUses(_)
            | Operation::RoutineSignature { .. }
            | Operation::CallRoutine(_) => {
                bail!("Unsupported routine operation")
            }
            Operation::Search { .. } | Operation::SearchObjects { .. } => {
                let (sql, bindings) = search::statement($source.engine, $operation)?;
                let mut query = sqlx::query(&sql);
                for value in bindings {
                    query = query.bind(value);
                }
                let mut columns = vec!["name".into(), "kind".into(), "database".into()];
                if matches!($operation, Operation::SearchObjects { .. }) {
                    columns.extend(["schema".into(), "parent".into(), "active".into()]);
                }
                return collect(
                    query.fetch(&mut $connection),
                    $operation,
                    columns,
                    $metadata,
                )
                .await;
            }
            Operation::Catalog { filter, cursor } => {
                let sql = catalog($catalog, *cursor);
                let rows = sqlx::query(&sql).bind(filter).fetch(&mut $connection);
                return collect(
                    rows,
                    $operation,
                    vec!["name".into(), "type".into()],
                    $metadata,
                )
                .await;
            }
            Operation::Describe(object) => {
                return $description(&mut $connection, $operation, object).await;
            }
            Operation::Browse { object, offset } if let Some((request, view)) = $view => {
                let mut selection =
                    table_view::Plan::$schema(&mut $connection, $source.engine, object, view)
                        .await?;
                if let Some(origin) = &request.count_origin {
                    origin.check_schema(&selection)?;
                    selection.sql = std::mem::take(&mut selection.count_sql);
                    let columns = headers($connection.prepare(&selection.sql).await?.columns())?;
                    let rows = table_view::fetch!($connection, selection);
                    return collect_page(rows, $operation, columns, $cell, 1, false).await;
                }
                selection
                    .sql
                    .push_str(&format!(" LIMIT {} OFFSET {offset}", view.page_size + 1));
                let sql = selection.sql.clone();
                plan = Some((request, object, view, selection));
                sql
            }
            Operation::Browse { object, offset } => {
                let keys = sqlx::query_scalar($keys)
                    .bind(object)
                    .fetch_all(&mut $connection)
                    .await?;
                browse($source.engine, object, keys, *offset)?
            }
            Operation::Edit { .. } | Operation::EditBatch(_) => {
                let affected = edit::$edit(&mut $connection, $operation, $session).await?;
                return Ok(Page {
                    affected,
                    ..Page::default()
                });
            }
            Operation::Query(sql) if $risk.changes() => {
                let result = sqlx::query(sql).execute(&mut $connection).await?;
                return Ok(Page {
                    affected: result.rows_affected(),
                    ..Page::default()
                });
            }
            Operation::Query(sql) => sql.clone(),
        };
        let columns = headers($connection.prepare(&sql).await?.columns())?;
        let mut page = if let Some((request, object, view, selection)) = plan {
            ensure!(columns == selection.columns, table_view::CHANGED);
            let rows = table_view::fetch!($connection, selection);
            let mut page =
                collect_page(rows, $operation, columns, $cell, view.page_size, false).await?;
            selection.attach(&mut page, object, request, view)?;
            page
        } else {
            collect($connection.fetch(sql.as_str()), $operation, columns, $cell).await?
        };
        if !$source.read_only
            && !$source.production
            && !page.truncated
            && let Operation::Browse { object, .. } = $operation
        {
            edit::$schema(&mut $connection, object)
                .await?
                .attach(&mut page, $source.engine);
        }
        Ok(page)
    }};
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SqliteFile {
    volume: u64,
    index: u64,
    created: Option<std::time::SystemTime>,
}

impl SqliteFile {
    pub(super) fn capture(source: &Source) -> Option<Self> {
        if source.engine != Engine::Sqlite || source.validate().is_err() {
            return None;
        }
        Self::from_path(std::path::Path::new(&source.database))
    }

    fn from_path(path: &std::path::Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let file = std::fs::metadata(path).ok()?;
            (file.is_file() && file.ino() != 0).then(|| Self {
                volume: file.dev(),
                index: file.ino(),
                created: file.created().ok(),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            use windows::Win32::{
                Foundation::HANDLE,
                Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
            };
            let file = std::fs::File::open(path).ok()?;
            let metadata = file.metadata().ok()?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // The file keeps this handle open for the duration of the synchronous lookup.
            unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            (metadata.is_file() && index != 0).then(|| Self {
                volume: info.dwVolumeSerialNumber.into(),
                index,
                created: metadata.created().ok(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }
}

#[cfg(unix)]
async fn verify_sqlite_handle(
    connection: &mut sqlx::SqliteConnection,
    session: &crate::Session,
) -> Result<()> {
    use libsqlite3_sys::{
        SQLITE_FCNTL_HAS_MOVED, SQLITE_OK, sqlite3_db_filename, sqlite3_file_control,
    };
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt as _,
        path::Path,
    };

    // The Unix VFS resolves symlinks before opening a file. Compare its resolved
    // path to the grant and ask the VFS whether the open file still occupies it.
    let mut handle = connection.lock_handle().await?;
    let database = handle.as_raw_handle().as_ptr();
    // SQLx holds the handle exclusively here. SQLite owns this NUL-terminated
    // pointer for as long as the main database remains attached.
    let name = unsafe { sqlite3_db_filename(database, c"main".as_ptr()) };
    ensure!(!name.is_null(), "Database session closed");
    let path = Path::new(OsStr::from_bytes(
        unsafe { CStr::from_ptr(name) }.to_bytes(),
    ));
    ensure!(
        session.sqlite_file.is_some() && SqliteFile::from_path(path) == session.sqlite_file,
        "Database session closed"
    );
    let mut moved = 1_i32;
    // SQLITE_FCNTL_HAS_MOVED requires an output pointer to a writable C int.
    let status = unsafe {
        sqlite3_file_control(
            database,
            c"main".as_ptr(),
            SQLITE_FCNTL_HAS_MOVED,
            std::ptr::from_mut(&mut moved).cast(),
        )
    };
    ensure!(status == SQLITE_OK && moved == 0, "Database session closed");
    Ok(())
}

pub(super) async fn check_sqlite_target(
    _connection: &mut sqlx::SqliteConnection,
    session: &crate::Session,
) -> Result<()> {
    ensure!(session.target_is_current(), "Database session closed");
    #[cfg(unix)]
    if let Err(error) = verify_sqlite_handle(_connection, session).await {
        session.close();
        return Err(error);
    }
    Ok(())
}

async fn open_sqlite(source: &Source, write: bool) -> Result<sqlx::SqliteConnection> {
    ensure!(
        tokio::fs::metadata(&source.database).await?.is_file(),
        "Expected a database file"
    );
    Ok(SqliteConnectOptions::new()
        .filename(&source.database)
        .create_if_missing(false)
        .read_only(!write)
        .pragma("trusted_schema", "OFF")
        .pragma("query_only", if write { "OFF" } else { "ON" })
        .busy_timeout(Duration::from_secs(3))
        .row_buffer_size(1)
        .disable_statement_logging()
        .connect()
        .await?)
}

async fn open_postgres(
    endpoint: &crate::transport::Endpoint,
    secret: &str,
    application: &str,
) -> Result<sqlx::PgConnection> {
    // SQLx reads these independently of .pgpass, even for programmatic connections.
    ensure!(
        ["PGOPTIONS", "PGSSLCERT", "PGSSLKEY", "PGSSLROOTCERT"]
            .iter()
            .all(|name| std::env::var_os(name).is_none()),
        "Postgres environment overrides are unsupported"
    );
    let source = &endpoint.source;
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&source.host)
        .port(source.port)
        .username(&source.user)
        .password(secret)
        .database(if source.database.is_empty() {
            &source.user
        } else {
            &source.database
        })
        .ssl_mode(match source.tls {
            TlsMode::Disabled => PgSslMode::Disable,
            TlsMode::Preferred => PgSslMode::Prefer,
            TlsMode::Required => PgSslMode::Require,
            TlsMode::VerifyCa => PgSslMode::VerifyCa,
            TlsMode::VerifyIdentity => PgSslMode::VerifyFull,
        })
        .application_name(application)
        .options([
            ("statement_timeout", "14000"),
            ("lock_timeout", "3000"),
            ("TimeZone", "UTC"),
            ("client_min_messages", "error"),
        ])
        .disable_statement_logging();
    if let Some(pem) = source.ca_pem().await? {
        options = options.ssl_root_cert_from_pem(pem);
    }
    if let Some(socket) = endpoint.socket() {
        let directory = socket
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Invalid PostgreSQL socket"))?;
        options = options.socket(directory);
    }
    Ok(options.connect().await?)
}

async fn open_mysql(
    endpoint: &crate::transport::Endpoint,
    secret: &str,
) -> Result<sqlx::MySqlConnection> {
    let source = &endpoint.source;
    let mut options = MySqlConnectOptions::new()
        .host(&source.host)
        .port(source.port)
        .username(&source.user)
        .pipes_as_concat(false)
        .ssl_mode(match source.tls {
            TlsMode::Disabled => MySqlSslMode::Disabled,
            TlsMode::Preferred => MySqlSslMode::Preferred,
            TlsMode::Required => MySqlSslMode::Required,
            TlsMode::VerifyCa => MySqlSslMode::VerifyCa,
            TlsMode::VerifyIdentity => MySqlSslMode::VerifyIdentity,
        })
        .disable_statement_logging();
    // An empty password would send a scramble instead of the protocol's empty response.
    if !secret.is_empty() {
        options = options.password(secret);
    }
    if !source.database.is_empty() {
        options = options.database(&source.database);
    }
    if let Some(pem) = source.ca_pem().await? {
        options = options.ssl_ca_from_pem(pem);
    }
    if let Some(socket) = endpoint.socket() {
        options = options.socket(socket);
    }
    let mut connection = options.connect().await?;
    connection
        .execute("SET SESSION innodb_lock_wait_timeout = 3, lock_wait_timeout = 3, autocommit = 1")
        .await?;
    Ok(connection)
}

async fn postgres_routines(connection: &mut sqlx::PgConnection, op: &Operation) -> Result<Page> {
    let query = if let Operation::Routine(name) = op {
        sqlx::query("SELECT r.routine_name::text AS name, r.routine_type::text AS kind,
            CASE WHEN r.routine_definition IS NOT NULL THEN pg_catalog.pg_get_functiondef(p.oid) END AS definition
            FROM information_schema.routines r JOIN pg_catalog.pg_proc p
              ON r.specific_name=p.proname || '_' || p.oid
            JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace AND n.nspname=r.routine_schema
            WHERE r.routine_schema=current_schema() AND r.routine_name=$1 AND p.prokind IN ('f','p')
            ORDER BY r.specific_name LIMIT 201").bind(name)
    } else if let Operation::RoutineUses(name) = op {
        sqlx::query("SELECT r.routine_name::text AS name, r.routine_type::text AS kind,
            CASE WHEN r.routine_definition IS NOT NULL THEN pg_catalog.pg_get_functiondef(p.oid) END AS definition
            FROM information_schema.routines r JOIN pg_catalog.pg_proc p
              ON r.specific_name=p.proname || '_' || p.oid
            JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace AND n.nspname=r.routine_schema
            WHERE r.routine_schema=current_schema() AND p.prokind IN ('f','p')
            AND (r.routine_definition IS NULL OR strpos(lower(r.routine_definition),lower($1))>0)
            ORDER BY r.specific_name LIMIT 201").bind(name)
    } else {
        sqlx::query("SELECT DISTINCT routine_name::text AS name, routine_type::text AS kind
            FROM information_schema.routines WHERE routine_schema=current_schema() ORDER BY 1,2 LIMIT 201")
    };
    collect(query.fetch(connection), op, vec![], postgres_cell).await
}

async fn mysql_routines(connection: &mut sqlx::MySqlConnection, op: &Operation) -> Result<Page> {
    let query = if let Operation::Routine(name) = op {
        sqlx::query(
            "SELECT ROUTINE_NAME AS name, ROUTINE_TYPE AS kind, ROUTINE_DEFINITION AS definition
            FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE() AND ROUTINE_NAME=?
            ORDER BY ROUTINE_TYPE LIMIT 201",
        )
        .bind(name)
    } else if let Operation::RoutineUses(name) = op {
        sqlx::query(
            "SELECT ROUTINE_NAME AS name, ROUTINE_TYPE AS kind, ROUTINE_DEFINITION AS definition
            FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE()
            AND (ROUTINE_DEFINITION IS NULL OR LOCATE(LOWER(?),LOWER(ROUTINE_DEFINITION))>0)
            ORDER BY ROUTINE_NAME, ROUTINE_TYPE LIMIT 201",
        )
        .bind(name)
    } else {
        sqlx::query("SELECT ROUTINE_NAME AS name, ROUTINE_TYPE AS kind
            FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE() ORDER BY 1,2 LIMIT 201")
    };
    collect(query.fetch(connection), op, vec![], mysql_metadata_cell).await
}

#[cfg(test)]
pub(super) async fn execute(
    source: &Source,
    secret: &str,
    operation: &Operation,
    risk: Risk,
) -> Result<Page> {
    execute_with_view(source, secret, operation, risk, None, None).await
}

pub(super) async fn execute_with_view(
    source: &Source,
    secret: &str,
    operation: &Operation,
    risk: Risk,
    view: Option<(&crate::Request, &crate::TableView)>,
    shared: Option<&crate::Session>,
) -> Result<Page> {
    ensure!(
        source.risk(operation)? == risk,
        "Operation authorization changed"
    );
    let endpoint = crate::transport::open(source).await?;
    let source = &endpoint.source;
    let verify = || {
        ensure!(
            shared.is_none_or(crate::Session::target_is_current),
            "Database session closed"
        );
        anyhow::Ok(())
    };
    verify()?;
    match source.engine {
        Engine::Sqlite => {
            let mut connection = open_sqlite(source, risk.changes()).await?;
            verify()?;
            if view.is_some() {
                connection.execute("BEGIN").await?;
            }
            // The worker can outlive the waiting future. Dropping the owner interrupts SQLite.
            let owner = Arc::new(());
            let running = Arc::downgrade(&owner);
            let start = Instant::now();
            let session = shared.cloned();
            connection
                .lock_handle()
                .await?
                .set_progress_handler(1000, move || {
                    running.strong_count() != 0
                        && start.elapsed() < Duration::from_secs(14)
                        && session.as_ref().is_none_or(crate::Session::active)
                });
            if let Some(session) = shared {
                check_sqlite_target(&mut connection, session).await?;
            }
            verify()?;
            run_sql!(
                connection,
                source,
                operation,
                risk,
                view,
                shared,
                sqlite_cell,
                sqlite_cell,
                "SELECT sqlite_version() AS version, count(*) AS objects FROM main.sqlite_schema",
                SQLITE_CATALOG,
                sqlite_description,
                SQLITE_KEYS,
                sqlite,
                apply_sqlite
            )
        }
        Engine::Postgres => {
            let mut connection = open_postgres(&endpoint, secret, "Luma Database").await?;
            if !risk.changes() {
                connection.execute("BEGIN READ ONLY").await?;
            }
            verify()?;
            if matches!(
                operation,
                Operation::Routines | Operation::Routine(_) | Operation::RoutineUses(_)
            ) {
                return postgres_routines(&mut connection, operation).await;
            }
            run_sql!(
                connection,
                source,
                operation,
                risk,
                view,
                shared,
                postgres_cell,
                postgres_cell,
                "SELECT version() AS version, current_schema() AS schema",
                POSTGRES_CATALOG,
                postgres_description,
                POSTGRES_KEYS,
                postgres,
                apply_postgres
            )
        }
        Engine::Mysql | Engine::Mariadb => {
            let mut connection = open_mysql(&endpoint, secret).await?;
            if !risk.changes() {
                connection
                    .execute(if source.engine == Engine::Mariadb {
                        "SET SESSION max_statement_time = 14"
                    } else {
                        "SET SESSION max_execution_time = 14000"
                    })
                    .await?;
                connection.execute("START TRANSACTION READ ONLY").await?;
            }
            verify()?;
            if matches!(
                operation,
                Operation::Routines | Operation::Routine(_) | Operation::RoutineUses(_)
            ) {
                return mysql_routines(&mut connection, operation).await;
            }
            let mysql_catalog = if source.lists_databases() {
                MYSQL_DATABASES
            } else {
                MYSQL_CATALOG
            };
            run_sql!(
                connection,
                source,
                operation,
                risk,
                view,
                shared,
                mysql_cell,
                mysql_metadata_cell,
                "SELECT VERSION() AS version, DATABASE() AS current_database",
                mysql_catalog,
                mysql_description,
                MYSQL_KEYS,
                mysql,
                apply_mysql
            )
        }
        _ => bail!("Not a SQL data source"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn local_source(file: &tempfile::NamedTempFile) -> Source {
        Source {
            id: Uuid::new_v4(),
            name: "SQLite test".into(),
            route: Default::default(),
            engine: Engine::Sqlite,
            host: String::new(),
            port: 0,
            user: String::new(),
            database: file.path().to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        }
    }

    async fn query(source: &Source, sql: &str) -> Result<Page> {
        let op = Operation::Query(sql.to_string());
        execute(source, "", &op, source.risk(&op)?).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_rejects_a_different_file_behind_a_restored_link() -> Result<()> {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir()?;
        let original = tempfile::NamedTempFile::new_in(directory.path())?;
        let other = tempfile::NamedTempFile::new_in(directory.path())?;
        let link = directory.path().join("shared.sqlite");
        let replace = |path: &std::path::Path| {
            let next = directory.path().join("next");
            symlink(path, &next)?;
            std::fs::rename(next, &link)
        };
        replace(original.path())?;
        let mut source = local_source(&original);
        source.database = link.to_string_lossy().into_owned();
        let session = crate::Session::new(source.clone(), crate::Grant::Data);
        replace(other.path())?;
        let mut connection = open_sqlite(&source, true).await?;
        replace(original.path())?;
        assert!(session.target_is_current());
        assert!(
            verify_sqlite_handle(&mut connection, &session)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn sql_result_preserves_storage_types_for_export() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = local_source(&file);
        let mut connection = open_sqlite(&source, true).await?;
        connection
            .execute(
                "CREATE TABLE values_to_copy (n, s, b, unknown);
            INSERT INTO values_to_copy VALUES (42, '42', X'0102', NULL), ('42', 42.5, '', NULL)",
            )
            .await?;
        let page = query(&source, "SELECT * FROM values_to_copy").await?;
        assert_eq!(
            page.numeric_cells,
            [[true, false, false, false], [false, true, false, false]]
        );
        assert_eq!(
            page.binary_cells,
            [[false, false, true, false], [false, false, false, false]]
        );
        let real = query(&source, "SELECT 1.0 AS exact_float, -0.0 AS signed_zero").await?;
        assert_eq!(
            real.rows,
            [[Some("1.0".to_owned()), Some("-0.0".to_owned())]]
        );
        assert!(!serde_json::to_string(&page)?.contains("_cells"));
        Ok(())
    }

    #[test]
    fn marks_truncation_even_when_utf8_crosses_the_cell_limit() {
        let mut page = Page::new(&["title"]);
        let text = "图".repeat(MAX_CELL / 3 + 1);
        assert!(page.push(vec![Some(display_bytes(text.as_bytes(), false))]));
        assert!(page.truncated);
        assert!(
            page.rows
                .iter()
                .flatten()
                .flatten()
                .any(|cell| cell.ends_with('…'))
        );
    }

    #[tokio::test]
    async fn sqlite_transactions_and_cancel() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        console::tests::exercise(&local_source(&file), "").await
    }

    #[tokio::test]
    async fn sqlite_real_file_browse_describe_and_query() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let mut source = local_source(&file);
        let initial = execute(&source, "", &Operation::Test, Risk::Metadata).await?;
        assert_eq!(initial.rows.len(), 1);
        query(
            &source,
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, value BLOB)",
        )
        .await?;
        query(&source, "CREATE INDEX title_index ON books(title)").await?;
        let inserted = query(
            &source,
            "INSERT INTO books VALUES (9223372036854775807, '', X'00FF'), (2, NULL, NULL)",
        )
        .await?;
        assert_eq!(inserted.affected, 2);
        let catalog = execute(
            &source,
            "",
            &Operation::Catalog {
                filter: "OOK".into(),
                cursor: 0,
            },
            Risk::Metadata,
        )
        .await?;
        assert_eq!(
            catalog.rows,
            vec![vec![Some("books".into()), Some("table".into())]]
        );
        let object = "books".to_string();
        let detail = execute(
            &source,
            "",
            &Operation::Describe(object.clone()),
            Risk::Metadata,
        )
        .await?;
        assert!(
            detail
                .rows
                .iter()
                .flatten()
                .flatten()
                .any(|value| value == "title_index")
        );
        assert!(
            detail
                .rows
                .iter()
                .flatten()
                .flatten()
                .any(|value| value.contains("CREATE TABLE"))
        );
        let data = execute(
            &source,
            "",
            &Operation::Browse {
                object: object.clone(),
                offset: 0,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(
            data.rows,
            vec![
                vec![Some("2".into()), None, None],
                vec![
                    Some(i64::MAX.to_string()),
                    Some(String::new()),
                    Some("BLOB (2 bytes) 0x00ff".into())
                ]
            ]
        );
        let empty = query(&source, "SELECT id, title FROM books WHERE id = 0").await?;
        assert!(empty.rows.is_empty());
        assert_eq!(empty.columns, ["id", "title"]);
        let plan = query(
            &source,
            "EXPLAIN QUERY PLAN SELECT * FROM books WHERE id = 2",
        )
        .await?;
        assert!(!plan.rows.is_empty());
        assert_eq!(
            query(&source, "UPDATE books SET title = 'new' WHERE id = 2")
                .await?
                .affected,
            1
        );
        assert_eq!(
            query(&source, "DELETE FROM books WHERE id = 2")
                .await?
                .affected,
            1
        );
        source.read_only = true;
        assert!(query(&source, "DROP TABLE books").await.is_err());
        assert!(
            execute(
                &source,
                "",
                &Operation::Query("DROP TABLE books".into()),
                Risk::Read
            )
            .await
            .is_err()
        );
        let attack = Operation::Browse {
            object: "books\"; DROP TABLE books; --".into(),
            offset: 0,
        };
        assert!(execute(&source, "", &attack, Risk::Read).await.is_err());
        assert_eq!(
            query(&source, "SELECT count(*) FROM books").await?.rows,
            vec![vec![Some("1".into())]]
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_caps_large_queries_and_paginates_by_primary_key() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = local_source(&file);
        let mut seed = SqliteConnectOptions::new()
            .filename(file.path())
            .connect()
            .await?;
        seed.execute("CREATE TABLE events (value TEXT, id INTEGER PRIMARY KEY)")
            .await?;
        seed.execute(
            "WITH RECURSIVE series(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM series WHERE n<201)
            INSERT INTO events SELECT 'item', n FROM series",
        )
        .await?;
        let page = execute(
            &source,
            "",
            &Operation::Browse {
                object: "events".into(),
                offset: 0,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(page.rows.len(), MAX_ROWS);
        assert_eq!(page.next, Some(200));
        assert!(page.editable);
        let last = execute(
            &source,
            "",
            &Operation::Browse {
                object: "events".into(),
                offset: 200,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(
            last.rows,
            vec![vec![Some("item".into()), Some("201".into())]]
        );
        assert_eq!(last.next, None);
        let all = query(&source, "SELECT * FROM events").await?;
        assert_eq!(all.rows.len(), MAX_ROWS);
        assert_eq!(all.next, None);
        assert!(all.truncated);
        Ok(())
    }
    async fn network_query(source: &Source, secret: &str, statement: &str) -> Result<Page> {
        let operation = Operation::Query(statement.to_owned());
        execute(source, secret, &operation, source.risk(&operation)?).await
    }

    async fn lock_timeout(source: &Source, secret: &str, update: &str) -> Result<()> {
        let start = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            network_query(source, secret, update),
        )
        .await?;
        let error = result.expect_err("The other transaction owns this row");
        let Some(sqlx::Error::Database(reason)) = error.downcast_ref::<sqlx::Error>() else {
            bail!("Expected a database lock timeout")
        };
        let expected_code = if source.engine == Engine::Postgres {
            "55P03"
        } else {
            "HY000"
        };
        assert_eq!(reason.code().as_deref(), Some(expected_code));
        assert!(start.elapsed() >= Duration::from_secs(2));
        Ok(())
    }

    async fn verify_edits(source: &Source, secret: &str) -> Result<()> {
        let table = format!("changes_{}", source.id.simple());
        let create =
            format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, title TEXT, notes TEXT)");
        network_query(source, secret, &create).await?;
        network_query(
            source,
            secret,
            &format!("INSERT INTO {table} VALUES (9007199254740993, 'Original', NULL)"),
        )
        .await?;
        let browse = Operation::Browse {
            object: table.clone(),
            offset: 0,
        };
        let page = execute(source, secret, &browse, Risk::Read).await?;
        assert!(page.editable, "{:?}", source.engine);
        let edit = |page: &Page, column: Option<&str>, value: Option<&str>| -> Result<Operation> {
            let row = page
                .rows
                .first()
                .ok_or_else(|| anyhow::anyhow!("Missing fixture"))?;
            Ok(Operation::Edit {
                object: table.clone(),
                original: page
                    .columns
                    .iter()
                    .cloned()
                    .zip(row.iter().cloned())
                    .collect(),
                column: column.map(String::from),
                value: value.map(String::from),
            })
        };
        let payload = "x'; DELETE FROM other; -- 🚀";
        let update = edit(&page, Some("notes"), Some(payload))?;
        let delete = edit(&page, None, None)?;
        network_query(
            source,
            secret,
            &format!("UPDATE {table} SET title='original' WHERE id=9007199254740993"),
        )
        .await?;
        assert!(execute(source, secret, &update, Risk::Write).await.is_err());
        assert!(execute(source, secret, &delete, Risk::Write).await.is_err());
        let latest = execute(source, secret, &browse, Risk::Read).await?;
        let update = edit(&latest, Some("notes"), Some(payload))?;
        assert_eq!(
            execute(source, secret, &update, Risk::Write)
                .await?
                .affected,
            1
        );
        assert!(execute(source, secret, &update, Risk::Write).await.is_err());
        let changed = execute(source, secret, &browse, Risk::Read).await?;
        assert_eq!(
            changed
                .rows
                .first()
                .and_then(|row| row.last())
                .and_then(Option::as_deref),
            Some(payload)
        );
        let null = edit(&changed, Some("notes"), None)?;
        assert_eq!(
            execute(source, secret, &null, Risk::Write).await?.affected,
            1
        );
        let after = execute(source, secret, &browse, Risk::Read).await?;
        assert_eq!(after.rows, latest.rows);
        let delete = edit(&after, None, None)?;
        assert_eq!(
            execute(source, secret, &delete, Risk::Write)
                .await?
                .affected,
            1
        );
        assert!(execute(source, secret, &delete, Risk::Write).await.is_err());
        assert!(
            execute(source, secret, &browse, Risk::Read)
                .await?
                .rows
                .is_empty()
        );
        network_query(source, secret, &format!("DROP TABLE {table}")).await?;
        if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
            let endpoint = crate::transport::open(source).await?;
            let mut connection = open_mysql(&endpoint, secret).await?;
            connection.execute(format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, title TEXT, notes TEXT) CHARACTER SET latin1"
            ).as_str()).await?;
            network_query(
                source,
                secret,
                &format!("INSERT INTO {table} VALUES (1, 'café', NULL)"),
            )
            .await?;
            let page = execute(source, secret, &browse, Risk::Read).await?;
            let invalid = edit(&page, Some("notes"), Some("🚀"))?;
            assert!(
                execute(source, secret, &invalid, Risk::Write)
                    .await
                    .is_err()
            );
            assert_eq!(
                execute(source, secret, &browse, Risk::Read).await?.rows,
                page.rows
            );
            let valid = edit(&page, Some("notes"), Some("résumé"))?;
            assert_eq!(
                execute(source, secret, &valid, Risk::Write).await?.affected,
                1
            );
            assert_eq!(
                execute(source, secret, &browse, Risk::Read).await?.rows,
                vec![vec![
                    Some("1".into()),
                    Some("café".into()),
                    Some("résumé".into())
                ]]
            );
            network_query(source, secret, &format!("DROP TABLE {table}")).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_edit_never_replaces_another_row_on_unique_conflict() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = local_source(&file);
        let mut seed = SqliteConnectOptions::new()
            .filename(file.path())
            .connect()
            .await?;
        seed.execute(
            "CREATE TABLE codes(id INTEGER PRIMARY KEY, code TEXT UNIQUE ON CONFLICT REPLACE);
            INSERT INTO codes VALUES (1, 'first'), (2, 'second')",
        )
        .await?;
        let before = query(&source, "SELECT * FROM codes ORDER BY id").await?;
        let edit = Operation::Edit {
            object: "codes".into(),
            original: vec![
                ("id".into(), Some("1".into())),
                ("code".into(), Some("first".into())),
            ],
            column: Some("code".into()),
            value: Some("second".into()),
        };
        assert!(execute(&source, "", &edit, Risk::Write).await.is_err());
        assert_eq!(
            query(&source, "SELECT * FROM codes ORDER BY id")
                .await?
                .rows,
            before.rows
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_edit_requires_unambiguous_values_and_live_identity() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = local_source(&file);
        verify_edits(&source, "").await?;
        let mut seed = SqliteConnectOptions::new()
            .filename(file.path())
            .connect()
            .await?;
        seed.execute("CREATE TABLE missing (name TEXT); INSERT INTO missing VALUES ('sample');
          CREATE VIEW overview AS SELECT * FROM missing;
          CREATE TABLE nullable(id TEXT PRIMARY KEY); INSERT INTO nullable VALUES (NULL);
          CREATE TABLE blobs(id INTEGER PRIMARY KEY, content BLOB); INSERT INTO blobs VALUES (1,X'CAFE');
          CREATE TABLE clipped(id INTEGER PRIMARY KEY, notes TEXT); INSERT INTO clipped VALUES (1,printf('%020000d',1));
          CREATE TABLE parent(id INTEGER PRIMARY KEY, notes TEXT); INSERT INTO parent VALUES (1, 'note');
          CREATE TABLE child(parent INTEGER REFERENCES parent(id) ON DELETE CASCADE); INSERT INTO child VALUES (1);").await?;
        for object in ["missing", "overview", "nullable", "blobs", "clipped"] {
            let page = execute(
                &source,
                "",
                &Operation::Browse {
                    object: object.into(),
                    offset: 0,
                },
                Risk::Read,
            )
            .await?;
            assert!(!page.editable, "{object}");
        }
        let original = vec![
            ("id".into(), Some("1".into())),
            ("notes".into(), Some("note".into())),
        ];
        let edit = Operation::Edit {
            object: "parent".into(),
            original,
            column: None,
            value: None,
        };
        assert!(execute(&source, "", &edit, Risk::Write).await.is_err());
        assert_eq!(query(&source, "SELECT * FROM child").await?.rows.len(), 1);
        assert_eq!(query(&source, "SELECT * FROM parent").await?.rows.len(), 1);
        seed.execute("ALTER TABLE parent ADD COLUMN changed TEXT")
            .await?;
        assert!(execute(&source, "", &edit, Risk::Write).await.is_err());
        Ok(())
    }

    async fn verify_network_driver(engine: Engine, port_variable: &str) -> Result<()> {
        use sqlx::Connection;
        let secret = zeroize::Zeroizing::new(std::env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        let source = Source {
            id: Uuid::new_v4(),
            name: engine.label().into(),
            route: Default::default(),
            engine,
            host: "127.0.0.1".into(),
            port: std::env::var(port_variable)?.parse()?,
            user: "luma".into(),
            database: "luma".into(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        console::tests::exercise(&source, &secret).await?;
        console::tests::routines(&source, &secret).await?;
        routine::tests::exercise(&source, &secret).await?;
        table_view::tests::exercise(&source, &secret).await?;
        verify_edits(&source, &secret).await?;
        let table = format!("driver_{}", source.id.simple());
        let version = execute(&source, &secret, &Operation::Test, Risk::Metadata).await?;
        assert_eq!(version.rows.len(), 1);
        assert!(
            execute(
                &source,
                "deliberately-invalid",
                &Operation::Test,
                Risk::Metadata
            )
            .await
            .is_err()
        );
        let create = format!(
            "CREATE TABLE {table} (id BIGINT PRIMARY KEY, label VARCHAR(128), amount DECIMAL(32,8), marker DATE)"
        );
        network_query(&source, &secret, &create).await?;
        let endpoint = crate::transport::open(&source).await?;
        if engine == Engine::Postgres {
            open_postgres(&endpoint, &secret, "Luma metadata test")
                .await?
                .execute(
                    format!("COMMENT ON COLUMN {table}.label IS 'fixture description'").as_str(),
                )
                .await?;
        } else {
            open_mysql(&endpoint, &secret)
                .await?
                .execute(format!("ALTER TABLE {table} MODIFY label VARCHAR(128) COMMENT 'fixture description'").as_str())
                .await?;
        }
        let insert = format!(
            "INSERT INTO {table} (id, label, amount, marker) VALUES (9223372036854775807, '原生 🚀', 123456789012345678901234.56780000, '2026-09-15')"
        );
        assert_eq!(network_query(&source, &secret, &insert).await?.affected, 1);
        search::tests::network(&source, &secret, &table).await?;
        let catalog = execute(
            &source,
            &secret,
            &Operation::Catalog {
                filter: table.clone(),
                cursor: 0,
            },
            Risk::Metadata,
        )
        .await?;
        assert_eq!(
            catalog
                .rows
                .first()
                .and_then(|row| row.first())
                .and_then(|value| value.as_ref()),
            Some(&table)
        );
        let details = execute(
            &source,
            &secret,
            &Operation::Describe(table.clone()),
            Risk::Metadata,
        )
        .await?;
        let fields = details
            .rows
            .iter()
            .filter_map(|row| {
                (row.first()?.as_deref()? == "column")
                    .then(|| row.get(1)?.as_deref())
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(fields, ["id", "label", "amount", "marker"]);
        assert!(details.rows.iter().any(|row| matches!(row.as_slice(),
            [Some(kind), Some(name), Some(comment)] if kind == "column comment" && name == "label" && comment == "fixture description"
        )));
        assert!(
            !details
                .agent_summary(true)
                .to_string()
                .contains("fixture description")
        );
        assert!(
            details
                .rows
                .iter()
                .flatten()
                .flatten()
                .any(|cell| cell == "index")
        );
        assert!(
            details
                .rows
                .iter()
                .flatten()
                .flatten()
                .any(|cell| cell == "amount")
        );
        if engine != Engine::Postgres {
            assert!(
                details
                    .rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|value| value.contains("CREATE TABLE"))
            );
        }
        let read = format!("SELECT id, label, amount, marker FROM {table}");
        let page = network_query(&source, &secret, &read).await?;
        assert_eq!(page.numeric_cells, [[true, false, true, false]]);
        assert_eq!(page.binary_cells, [[false; 4]]);
        assert_eq!(
            page.rows,
            vec![vec![
                Some(i64::MAX.to_string()),
                Some("原生 🚀".into()),
                Some("123456789012345678901234.56780000".into()),
                Some("2026-09-15".into())
            ]]
        );
        let browse = Operation::Browse {
            object: table.clone(),
            offset: 0,
        };
        assert_eq!(
            execute(&source, &secret, &browse, Risk::Read).await?.rows,
            page.rows
        );
        let explain = format!("EXPLAIN {read}");
        assert!(
            !network_query(&source, &secret, &explain)
                .await?
                .rows
                .is_empty()
        );

        let update = format!("UPDATE {table} SET label='changed' WHERE id=9223372036854775807");
        let mut read_only = source.clone();
        read_only.read_only = true;
        assert!(network_query(&read_only, &secret, &update).await.is_err());
        if engine == Engine::Postgres {
            let mut connection = PgConnectOptions::new_without_pgpass()
                .host(&source.host)
                .port(source.port)
                .username(&source.user)
                .password(&secret)
                .database(&source.database)
                .ssl_mode(PgSslMode::Disable)
                .disable_statement_logging()
                .connect()
                .await?;
            let mut transaction = connection.begin().await?;
            transaction.execute(update.as_str()).await?;
            lock_timeout(&source, &secret, &update).await?;
            transaction.rollback().await?;
        } else {
            let mut connection = MySqlConnectOptions::new()
                .host(&source.host)
                .port(source.port)
                .username(&source.user)
                .password(&secret)
                .database(&source.database)
                .ssl_mode(MySqlSslMode::Disabled)
                .disable_statement_logging()
                .connect()
                .await?;
            let mut transaction = connection.begin().await?;
            transaction.execute(update.as_str()).await?;
            lock_timeout(&source, &secret, &update).await?;
            transaction.rollback().await?;
        }
        assert_eq!(
            network_query(&source, &secret, &read).await?.rows,
            page.rows
        );
        assert_eq!(network_query(&source, &secret, &update).await?.affected, 1);
        let delete = format!("DELETE FROM {table} WHERE id=9223372036854775807");
        assert_eq!(network_query(&source, &secret, &delete).await?.affected, 1);
        assert!(
            network_query(&source, &secret, &read)
                .await?
                .rows
                .is_empty()
        );
        let audit = tempfile::tempdir()?;
        let session = crate::Session::new(source.clone(), crate::Grant::None);
        let operation = Operation::Query(format!(
            "ALTER TABLE {} ADD COLUMN {} INTEGER",
            quote(engine, &table)?,
            quote(engine, "extra")?
        ));
        let change = crate::Request::prepare(
            session,
            crate::Actor::User,
            operation,
            audit.path().join("ddl.log"),
        )
        .await?
        .with_schema_change(table.clone(), details)?;
        change.execute(secret.clone(), true).await?;
        let after = execute(
            &source,
            &secret,
            &Operation::Describe(table.clone()),
            Risk::Metadata,
        )
        .await?;
        assert!(
            after
                .rows
                .iter()
                .any(|row| row.get(1).and_then(Option::as_deref) == Some("extra"))
        );
        network_query(&source, &secret, &format!("DROP TABLE {table}")).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "Requires the isolated Luma Database PostgreSQL fixture"]
    async fn postgres_types_and_lock_timeout() -> Result<()> {
        verify_network_driver(Engine::Postgres, "LUMA_DATABASE_TEST_POSTGRES_PORT").await
    }

    #[tokio::test]
    #[ignore = "Requires the isolated Luma Database MySQL fixture"]
    async fn mysql_types_and_lock_timeout() -> Result<()> {
        verify_network_driver(Engine::Mysql, "LUMA_DATABASE_TEST_MYSQL_PORT").await
    }

    #[tokio::test]
    #[ignore = "Requires the isolated Luma Database MariaDB fixture"]
    async fn mariadb_types_and_lock_timeout() -> Result<()> {
        verify_network_driver(Engine::Mariadb, "LUMA_DATABASE_TEST_MARIADB_PORT").await
    }
}
