use anyhow::{Result, bail, ensure};
use sqlx::{Connection, Executor};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

use super::{quote, table_view, validate_identifier};
use crate::{Engine, MAX_BYTES, MAX_CELL, MAX_ROWS, Operation, Page, Session, TableView};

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
    CASE WHEN x.hidden=0 THEN upper(x.type) ELSE '' END, x.pk,
    x.[notnull], x.dflt_value IS NOT NULL,
    x.pk=1 AND upper(x.type)='INTEGER' AND NOT EXISTS
      (SELECT 1 FROM pragma_index_list(?1,'main') WHERE origin='pk')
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
      THEN 1 ELSE 0 END::bigint, a.attnotnull::int::bigint, a.atthasdef::int::bigint, 0::bigint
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
      THEN UPPER(IF(c.DATA_TYPE IN ('decimal','numeric'), c.COLUMN_TYPE,
        CONCAT(c.DATA_TYPE,IF(LOWER(c.COLUMN_TYPE) LIKE '% unsigned%', ' UNSIGNED', ''))))
      ELSE '' END AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci,
    CAST(c.COLUMN_KEY='PRI' AS SIGNED), CAST(c.IS_NULLABLE='NO' AS SIGNED),
    CAST(c.COLUMN_DEFAULT IS NOT NULL AS SIGNED), CAST(c.EXTRA='auto_increment' AS SIGNED)
    FROM information_schema.COLUMNS c JOIN information_schema.TABLES t
      ON t.TABLE_SCHEMA=c.TABLE_SCHEMA AND t.TABLE_NAME=c.TABLE_NAME
      AND BINARY t.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY t.TABLE_NAME=BINARY c.TABLE_NAME
    WHERE c.TABLE_SCHEMA=DATABASE() AND c.TABLE_NAME=? AND t.TABLE_TYPE='BASE TABLE' AND t.ENGINE='InnoDB'
      AND BINARY c.TABLE_SCHEMA=BINARY DATABASE() AND BINARY c.TABLE_NAME=BINARY ?
      AND NOT EXISTS (SELECT 1 FROM information_schema.TRIGGERS tr
        WHERE tr.TRIGGER_SCHEMA=c.TABLE_SCHEMA AND tr.EVENT_OBJECT_TABLE=c.TABLE_NAME)
      AND NOT EXISTS (SELECT 1 FROM information_schema.REFERENTIAL_CONSTRAINTS f
        WHERE f.UNIQUE_CONSTRAINT_SCHEMA=c.TABLE_SCHEMA AND f.REFERENCED_TABLE_NAME=c.TABLE_NAME
          AND (f.DELETE_RULE IN ('CASCADE', 'SET NULL') OR f.UPDATE_RULE IN ('CASCADE', 'SET NULL')))
    ORDER BY c.ORDINAL_POSITION LIMIT 65";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Integer { min: i64, max: i64 },
    Text,
    Decimal(Decimal),
}

impl Kind {
    fn integer(engine: Engine, declaration: &str) -> Option<Self> {
        let unsigned = declaration.ends_with(" UNSIGNED");
        if unsigned && !matches!(engine, Engine::Mysql | Engine::Mariadb) {
            return None;
        }
        let bits = match declaration.strip_suffix(" UNSIGNED").unwrap_or(declaration) {
            "TINYINT" => 8,
            "SMALLINT" | "INT2" => 16,
            "MEDIUMINT" => 24,
            "INT" | "INTEGER" | "INT4" => 32,
            "BIGINT" | "INT8" => 64,
            _ => return None,
        };
        // SQLite uses a signed 64-bit value independent of the declared width.
        let (min, max) = if engine == Engine::Sqlite || bits == 64 {
            (if unsigned { 0 } else { i64::MIN }, i64::MAX)
        } else if unsigned {
            (0, (1_i64 << bits) - 1)
        } else {
            let boundary = 1_i64 << (bits - 1);
            (-boundary, boundary - 1)
        };
        Some(Self::Integer { min, max })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Debug, PartialEq, Eq)]
struct Field {
    declaration: String,
    not_null: bool,
    default: bool,
    automatic: bool,
    name: String,
    kind: Kind,
    primary: bool,
}

impl Field {
    fn accepts(&self, value: Option<&str>) -> bool {
        let Some(text) = value else {
            return !self.primary && !self.not_null;
        };
        match self.kind {
            Kind::Integer { min, max } => text
                .parse::<i64>()
                .is_ok_and(|number| (min..=max).contains(&number) && number.to_string() == text),
            Kind::Text => {
                text.len() <= MAX_CELL && !text.contains('\0') && !text.starts_with("BLOB (")
            }
            Kind::Decimal(decimal) => decimal.accepts(text),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct EditSchema {
    engine: Engine,
    fields: Vec<Field>,
}

impl Page {
    pub fn can_insert(&self) -> bool {
        !self.truncated
            && self.edit_schema.is_some()
            && self.table_origin.is_some()
            && self.result_id.is_some()
    }

    /// Re-reading a renamed or recreated relation is not a new baseline for the old edits.
    pub fn can_rebase_onto(&self, fresh: &Self) -> bool {
        self.can_insert()
            && fresh.can_insert()
            && !self.truncated
            && !fresh.truncated
            && self.columns == fresh.columns
            && self.edit_schema == fresh.edit_schema
            && self
                .table_origin
                .as_ref()
                .zip(fresh.table_origin.as_ref())
                .is_some_and(|(origin, latest)| origin.same_relation(latest))
    }
}

#[cfg(test)]
type Schema = EditSchema;
type Column = (String, String, i64, i64, i64, i64);

pub(super) struct Inspection(Result<EditSchema, &'static str>);

impl Inspection {
    pub(super) fn attach(self, page: &mut Page, engine: Engine) {
        match self.0 {
            Ok(mut schema) if schema.editable(page) => {
                schema.engine = engine;
                page.editable = !page.rows.is_empty();
                page.edit_schema = Some(Arc::new(schema));
            }
            Ok(_) => {
                page.edit_blocked =
                    Some("This page contains values that cannot be verified exactly.")
            }
            Err(reason) => page.edit_blocked = Some(reason),
        }
    }
}

impl EditSchema {
    #[cfg(test)]
    fn from_columns(engine: Engine, columns: Vec<(String, String, i64)>) -> Option<Self> {
        Self::inspect(
            engine,
            columns
                .into_iter()
                .map(|(name, kind, key)| (name, kind, key, 0, 0, 0))
                .collect(),
        )
        .ok()
    }

    fn inspect(engine: Engine, columns: Vec<Column>) -> Result<Self, &'static str> {
        if columns.is_empty() {
            return Err("Grid editing requires a base table without triggers or cascading writes.");
        }
        if columns.len() > 64 {
            return Err("Grid editing supports up to 64 columns for original value checks.");
        }
        if !columns.iter().any(|(_, _, key, ..)| *key > 0) {
            return Err("This table has no verifiable primary key.");
        }
        let mut fields = Vec::with_capacity(columns.len());
        for (name, declaration, key, not_null, default, automatic) in columns {
            validate_identifier(&name).map_err(|_| "Invalid database object name")?;
            let kind = match declaration.as_str() {
                "TEXT" | "VARCHAR" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" => Kind::Text,
                "" => {
                    return Err("Generated, hidden or read-only columns prevent safe grid edits.");
                }
                declaration => Kind::integer(engine, declaration)
                    .or_else(|| Decimal::parse(engine, declaration).map(Kind::Decimal))
                    .ok_or("A column type cannot be compared exactly in the grid.")?,
            };
            fields.push(Field {
                name,
                kind,
                declaration,
                primary: key > 0,
                not_null: not_null != 0,
                default: default != 0,
                automatic: automatic != 0,
            });
        }
        Ok(Self { fields, engine })
    }

    fn editable(&self, page: &Page) -> bool {
        !page.truncated
            && page.rows.len() <= MAX_ROWS
            && self
                .fields
                .iter()
                .map(|field| &field.name)
                .eq(page.columns.iter())
            && page.rows.iter().all(|row| {
                row.len() == self.fields.len()
                    && self
                        .fields
                        .iter()
                        .zip(row)
                        .all(|(field, value)| field.accepts(value.as_deref()))
            })
    }

    pub fn column_type(&self, column: usize) -> Option<&str> {
        self.fields
            .get(column)
            .map(|field| field.declaration.as_str())
    }

    pub fn primary(&self, column: usize) -> bool {
        self.fields.get(column).is_some_and(|field| field.primary)
    }

    pub fn accepts(&self, column: usize, value: Option<&str>) -> bool {
        self.fields
            .get(column)
            .is_some_and(|field| field.accepts(value))
    }

    pub fn accepts_insert(&self, column: usize, value: Option<&str>) -> bool {
        // Unless NO_AUTO_VALUE_ON_ZERO is enabled, the server substitutes a
        // generated key for 0. A lookup by 0 could then verify an unrelated row.
        self.accepts(column, value)
            && !(value == Some("0")
                && matches!(self.engine, Engine::Mysql | Engine::Mariadb)
                && self.fields.get(column).is_some_and(|field| field.automatic))
    }

    pub fn can_omit(&self, column: usize) -> bool {
        self.fields.get(column).is_some_and(|field| {
            if field.primary {
                field.automatic || self.engine == Engine::Postgres && field.default
            } else {
                !field.not_null || field.default || field.automatic
            }
        })
    }

    fn key<'a>(
        &self,
        original: Option<&'a [Option<String>]>,
        values: &'a [(usize, Option<String>)],
    ) -> Option<Vec<&'a str>> {
        self.fields
            .iter()
            .enumerate()
            .filter(|(_, field)| field.primary)
            .map(|(column, field)| {
                let value = values
                    .iter()
                    .find(|(index, _)| *index == column)
                    .map(|(_, value)| value)
                    .or_else(|| original?.get(column))?
                    .as_deref()?;
                Some(
                    if matches!(field.kind, Kind::Decimal(_)) && value.contains('.') {
                        value.trim_end_matches('0').trim_end_matches('.')
                    } else {
                        value
                    },
                )
            })
            .collect()
    }
}

pub(super) async fn sqlite(
    connection: &mut sqlx::SqliteConnection,
    object: &str,
) -> Result<Inspection> {
    Ok(Inspection(EditSchema::inspect(
        Engine::Sqlite,
        sqlx::query_as(SQLITE)
            .bind(object)
            .fetch_all(connection)
            .await?,
    )))
}

pub(super) async fn postgres(
    connection: &mut sqlx::PgConnection,
    object: &str,
) -> Result<Inspection> {
    Ok(Inspection(EditSchema::inspect(
        Engine::Postgres,
        sqlx::query_as(POSTGRES)
            .bind(object)
            .fetch_all(connection)
            .await?,
    )))
}

pub(super) async fn mysql(
    connection: &mut sqlx::MySqlConnection,
    object: &str,
) -> Result<Inspection> {
    if !super::mysql_can_inspect_triggers(connection, object).await? {
        return Ok(Inspection(Err(
            "Cannot verify trigger permissions for grid editing.",
        )));
    }
    Ok(Inspection(EditSchema::inspect(
        Engine::Mysql,
        sqlx::query_as(MYSQL)
            .bind(object)
            .bind(object)
            .fetch_all(connection)
            .await?,
    )))
}

type Values = Vec<(usize, Option<String>)>;

/// Row numbers refer only to the unchanged browse page. They never enter SQL.
pub enum EditChange {
    Update { row: usize, values: Values },
    Delete { row: usize },
    Insert { values: Values },
}

struct Batch {
    id: Uuid,
    page: Arc<Page>,
    schema: Arc<EditSchema>,
    origin: table_view::Origin,
    changes: Vec<EditChange>,
    dispatched: AtomicBool,
}

#[derive(Clone)]
pub struct EditBatch(Arc<Batch>);

impl std::fmt::Debug for EditBatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditBatch")
            .field("id", &self.id())
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for EditBatch {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl EditBatch {
    pub fn new(page: Arc<Page>, changes: Vec<EditChange>) -> Result<Self> {
        let schema = page
            .edit_schema
            .clone()
            .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
        let origin = page
            .table_origin
            .clone()
            .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
        ensure!(
            page.can_insert() && (page.editable || page.rows.is_empty()) && schema.editable(&page),
            CONFLICT
        );
        ensure!(
            !changes.is_empty() && changes.len() <= MAX_ROWS,
            "Invalid edit"
        );
        let mut seen = BTreeSet::new();
        let mut identities = BTreeSet::new();
        let mut replacement_keys = BTreeSet::new();
        let mut inserting = false;
        let mut bytes = 0usize;
        for change in &changes {
            let (row, values) = match change {
                EditChange::Update { row, values } => {
                    ensure!(!values.is_empty(), "No changes");
                    (Some(*row), values.as_slice())
                }
                EditChange::Delete { row } => (Some(*row), &[][..]),
                EditChange::Insert { values } => (None, values.as_slice()),
            };
            let original = if let Some(row) = row {
                // An auto-generated key must never satisfy the original predicate
                // of a later update or deletion in this same transaction.
                ensure!(!inserting, "Invalid edit");
                ensure!(seen.insert(row), "Invalid edit");
                Some(
                    page.rows
                        .get(row)
                        .ok_or_else(|| anyhow::anyhow!(CONFLICT))?,
                )
            } else {
                inserting = true;
                None
            };
            // A stale second row could otherwise be recreated by an earlier key
            // edit and pass even a full old-value predicate inside this transaction.
            let original_key = schema.key(original.map(Vec::as_slice), &[]);
            if let Some(identity) = original_key.as_ref() {
                ensure!(identities.insert(identity.clone()), "Invalid edit");
            }
            if let Some(identity) = schema.key(original.map(Vec::as_slice), values)
                && original_key.as_ref() != Some(&identity)
            {
                ensure!(
                    replacement_keys.insert(identity),
                    "Duplicate primary key in grid changes."
                );
            }
            let mut assigned = BTreeSet::new();
            for (column, value) in values {
                if inserting && value.as_deref() == Some("0") && schema.accepts(*column, Some("0"))
                {
                    ensure!(
                        schema.accepts_insert(*column, Some("0")),
                        "Use DEFAULT instead of zero for an auto-increment column."
                    );
                }
                ensure!(
                    assigned.insert(*column) && schema.accepts(*column, value.as_deref()),
                    "Invalid edit"
                );
                ensure!(
                    original.is_none_or(|cells| cells.get(*column) != Some(value)),
                    "No changes"
                );
                bytes = bytes.saturating_add(
                    size_of::<(usize, Option<String>)>() + value.as_ref().map_or(0, String::len),
                );
            }
            ensure!(bytes <= MAX_BYTES, "Grid changes exceed the size limit.");
            if original.is_none() {
                ensure!(
                    (0..schema.fields.len())
                        .all(|index| assigned.contains(&index) || schema.can_omit(index)),
                    "Enter all required values before review."
                );
            }
        }
        ensure!(
            identities.is_disjoint(&replacement_keys),
            "Another edited row already uses this key."
        );
        Ok(Self(Arc::new(Batch {
            id: Uuid::new_v4(),
            page,
            schema,
            origin,
            changes,
            dispatched: AtomicBool::new(false),
        })))
    }

    pub fn id(&self) -> Uuid {
        self.0.id
    }
    pub fn object(&self) -> &str {
        &self.0.origin.object
    }
    pub fn len(&self) -> usize {
        self.0.changes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.changes.is_empty()
    }
    pub(super) fn engine(&self) -> Engine {
        self.0.schema.engine
    }
    pub fn dispatched(&self) -> bool {
        self.0.dispatched.load(Ordering::Acquire)
    }

    pub(crate) fn check_session(&self, session: &Session) -> Result<()> {
        ensure!(
            session.source().engine == self.engine() && !self.dispatched(),
            CONFLICT
        );
        table_view::Origin::check(
            session,
            &Operation::Browse {
                object: self.object().to_owned(),
                offset: 0,
            },
            &self.0.page,
        )
    }

    pub fn statements(&self, index: usize) -> Result<Vec<EditStatement>> {
        let change = self
            .0
            .changes
            .get(index)
            .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
        let row = |row: usize| {
            self.0
                .page
                .rows
                .get(row)
                .map(Vec::as_slice)
                .ok_or_else(|| anyhow::anyhow!(CONFLICT))
        };
        let (original, values) = match change {
            EditChange::Update { row: index, values } => {
                (Some(row(*index)?), Some(values.as_slice()))
            }
            EditChange::Delete { row: index } => (Some(row(*index)?), None),
            EditChange::Insert { values } => (None, Some(values.as_slice())),
        };
        EditStatement::build(&self.0.schema, self.object(), original, values)
    }
}

#[derive(Debug)]
pub struct EditRollback {
    /// Zero-based position in the reviewed batch, if a particular change failed.
    pub change: Option<usize>,
}

impl std::fmt::Display for EditRollback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(CONFLICT)
    }
}
impl std::error::Error for EditRollback {}

#[derive(Default)]
pub struct EditStatement {
    pub sql: String,
    pub parameters: Vec<Option<String>>,
}

impl EditStatement {
    fn bind(&mut self, engine: Engine, field: &Field, value: Option<&str>) -> String {
        self.parameters.push(value.map(str::to_owned));
        match (engine, field.kind) {
            (Engine::Postgres, Kind::Integer { .. }) => {
                format!("CAST(${}::text AS BIGINT)", self.parameters.len())
            }
            (Engine::Postgres, Kind::Text) => format!("${}::text", self.parameters.len()),
            (Engine::Postgres, Kind::Decimal(_)) => format!(
                "CAST(${}::text AS pg_catalog.numeric)",
                self.parameters.len()
            ),
            (Engine::Sqlite, Kind::Integer { .. }) => "CAST(? AS INTEGER)".into(),
            (Engine::Mysql | Engine::Mariadb, Kind::Integer { .. }) => "CAST(? AS SIGNED)".into(),
            // A DECIMAL compared directly to a string can be coerced to DOUBLE. Both
            // predicates and assignments must use the exact, previously checked scale.
            (Engine::Mysql | Engine::Mariadb, Kind::Decimal(decimal)) => format!(
                "CAST(? AS DECIMAL({},{}))",
                decimal.precision, decimal.scale
            ),
            _ => "?".into(),
        }
    }

    fn predicate(
        &mut self,
        engine: Engine,
        field: &Field,
        expected: Option<&str>,
    ) -> Result<String> {
        ensure!(field.accepts(expected), CONFLICT);
        let identifier = quote(engine, &field.name)?;
        let Some(text) = expected else {
            return Ok(format!("{identifier} IS NULL"));
        };
        let argument = self.bind(engine, field, Some(text));
        // Default collations can ignore case and trailing spaces. SQLite can also
        // store different storage classes in one declared column.
        Ok(match (engine, field.kind) {
            (Engine::Sqlite, Kind::Text) => {
                format!("typeof({identifier})='text' AND {identifier} COLLATE BINARY = {argument}")
            }
            (Engine::Sqlite, Kind::Integer { .. }) => {
                format!("typeof({identifier})='integer' AND {identifier} = {argument}")
            }
            (Engine::Postgres, Kind::Text) => {
                format!("{identifier}::text COLLATE \"C\" = {argument}")
            }
            (Engine::Mysql | Engine::Mariadb, Kind::Text) => {
                format!(
                    "CAST(CONVERT({identifier} USING utf8mb4) AS BINARY) = CAST({argument} AS BINARY)"
                )
            }
            _ => format!("{identifier} = {argument}"),
        })
    }

    fn build(
        schema: &EditSchema,
        object: &str,
        original: Option<&[Option<String>]>,
        values: Option<&[(usize, Option<String>)]>,
    ) -> Result<Vec<Self>> {
        let engine = schema.engine;
        let table = quote(engine, object)?;
        let mut write = Self::default();
        let mut columns = Vec::new();
        let mut bindings = Vec::new();
        for (column, value) in values.unwrap_or_default() {
            let field = schema
                .fields
                .get(*column)
                .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
            ensure!(field.accepts(value.as_deref()), CONFLICT);
            columns.push(quote(engine, &field.name)?);
            bindings.push(write.bind(engine, field, value.as_deref()));
        }
        // A table-level ON CONFLICT REPLACE can delete another row without
        // incrementing SQLite's change counter. Override it for grid edits.
        let abort = if engine == Engine::Sqlite {
            " OR ABORT"
        } else {
            ""
        };
        if let Some(original) = original {
            ensure!(original.len() == schema.fields.len(), CONFLICT);
            let mut predicates = Vec::new();
            for (field, old) in schema.fields.iter().zip(original) {
                predicates.push(write.predicate(engine, field, old.as_deref())?);
            }
            let condition = predicates.join(" AND ");
            if values.is_none() {
                write.sql = format!("DELETE FROM {table} WHERE {condition}");
                return Ok(vec![write]);
            }
            let assignments = columns
                .iter()
                .zip(&bindings)
                .map(|(column, binding)| format!("{column} = {binding}"))
                .collect::<Vec<_>>();
            write.sql = format!(
                "UPDATE{abort} {table} SET {} WHERE {condition}",
                assignments.join(", ")
            );
        } else {
            let body = if columns.is_empty() {
                if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                    "() VALUES ()".to_string()
                } else {
                    "DEFAULT VALUES".to_string()
                }
            } else {
                format!("({}) VALUES ({})", columns.join(", "), bindings.join(", "))
            };
            write.sql = format!("INSERT{abort} INTO {table} {body}");
        }

        // PostgreSQL can return a generated key of any supported type. Check the
        // one inserted row directly, without guessing the name of a sequence.
        let returning = original.is_none() && engine == Engine::Postgres;
        let mut read = Self::default();
        let verifier = if returning { &mut write } else { &mut read };
        let mut predicates = Vec::new();
        for (index, field) in schema.fields.iter().enumerate() {
            let value = values
                .unwrap_or_default()
                .iter()
                .find(|(column, _)| *column == index)
                .map(|(_, value)| value)
                .or_else(|| original?.get(index));
            if let Some(value) = value {
                predicates.push(verifier.predicate(engine, field, value.as_deref())?);
            } else if field.primary {
                ensure!(schema.can_omit(index), CONFLICT);
                let column = quote(engine, &field.name)?;
                predicates.push(match engine {
                    Engine::Sqlite => format!("{column} = last_insert_rowid()"),
                    Engine::Mysql | Engine::Mariadb => format!("{column} = LAST_INSERT_ID()"),
                    Engine::Postgres => format!("{column} IS NOT NULL"),
                    _ => bail!(CONFLICT),
                });
            }
        }
        ensure!(!predicates.is_empty(), CONFLICT);
        let condition = predicates.join(" AND ");
        if returning {
            write.sql = format!(
                "WITH inserted AS ({} RETURNING *) SELECT 1 FROM inserted WHERE {condition}",
                write.sql
            );
            return Ok(vec![write]);
        }
        read.sql = format!("SELECT 1 FROM {table} WHERE {condition}");
        Ok(vec![write, read])
    }

    fn single(schema: &EditSchema, operation: &Operation) -> Result<Vec<Self>> {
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
                .fields
                .iter()
                .map(|field| &field.name)
                .eq(original.iter().map(|(name, _)| name)),
            CONFLICT
        );
        let cells = original
            .iter()
            .map(|(_, old)| old.clone())
            .collect::<Vec<_>>();
        let values = if let Some(column) = column {
            let index = schema
                .fields
                .iter()
                .position(|field| &field.name == column)
                .ok_or_else(|| anyhow::anyhow!(CONFLICT))?;
            Some([(index, value.clone())])
        } else {
            None
        };
        Self::build(
            schema,
            object,
            Some(&cells),
            values.as_ref().map(|values| values.as_slice()),
        )
    }
}

fn target<'a>(
    operation: &'a Operation,
    session: Option<&Session>,
) -> Result<(&'a str, Option<&'a EditBatch>)> {
    match operation {
        Operation::Edit { object, .. } => Ok((object, None)),
        Operation::EditBatch(batch) => {
            batch.check_session(session.ok_or_else(|| anyhow::anyhow!(CONFLICT))?)?;
            Ok((batch.object(), Some(batch)))
        }
        _ => bail!(CONFLICT),
    }
}

async fn sqlite_changes(connection: &mut sqlx::SqliteConnection) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT total_changes()")
        .fetch_one(connection)
        .await?)
}

macro_rules! apply {
    ($transaction:ident, $schema:ident, $operation:ident, $session:ident, $object:ident, $batch:ident $(, $counter:ident)?) => {{
        let mut position = None;
        let count = $batch.map_or(1, EditBatch::len);
        let result: Result<()> = async {
            let mut schema = $schema(&mut $transaction, $object).await?.0.map_err(anyhow::Error::msg)?;
            if let Some(batch) = $batch {
                schema.engine = batch.engine();
                ensure!(&schema == batch.0.schema.as_ref(), CONFLICT);
                let plan = table_view::Plan::$schema(&mut $transaction, schema.engine, $object, &TableView::default()).await?;
                batch.0.origin.check_schema(&plan)?;
                ensure!(!batch.0.dispatched.swap(true, Ordering::AcqRel), CONFLICT);
            }
            for index in 0..count {
                position = Some(index);
                ensure!($session.is_none_or(Session::target_is_current), CONFLICT);
                let commands = match $batch {
                    Some(batch) => batch.statements(index)?,
                    None => EditStatement::single(&schema, $operation)?,
                };
                $(
                    let before = $counter(&mut $transaction).await?;
                )?
                for (step, command) in commands.into_iter().enumerate() {
                    let mut query = sqlx::query(&command.sql);
                    for value in command.parameters {
                        query = query.bind(value);
                    }
                    if step == 0 {
                        let affected = query.execute(&mut *$transaction).await?.rows_affected();
                        ensure!(affected == 1, CONFLICT);
                    } else {
                        ensure!(query.fetch_optional(&mut *$transaction).await?.is_some(), CONFLICT);
                    }
                }
                $(
                    ensure!($counter(&mut $transaction).await?.checked_sub(before) == Some(1), CONFLICT);
                )?
            }
            ensure!($session.is_none_or(Session::target_is_current), CONFLICT);
            Ok(())
        }.await;
        if result.is_err() {
            // Only an acknowledged rollback makes the draft safe to correct and resubmit.
            $transaction.rollback().await?;
            return Err(EditRollback { change: position }.into());
        }
        $transaction.commit().await?;
        Ok(count as u64)
    }};
}

pub(super) async fn apply_sqlite(
    connection: &mut sqlx::SqliteConnection,
    operation: &Operation,
    session: Option<&Session>,
) -> Result<u64> {
    let (object, batch) = target(operation, session)?;
    let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(session) = session {
        super::check_sqlite_target(&mut transaction, session).await?;
    }
    apply!(
        transaction,
        sqlite,
        operation,
        session,
        object,
        batch,
        sqlite_changes
    )
}

pub(super) async fn apply_postgres(
    connection: &mut sqlx::PgConnection,
    operation: &Operation,
    session: Option<&Session>,
) -> Result<u64> {
    let (object, batch) = target(operation, session)?;
    let mut transaction = connection.begin().await?;
    let lock = format!(
        "LOCK TABLE ONLY {} IN ROW EXCLUSIVE MODE",
        quote(Engine::Postgres, object)?
    );
    transaction.execute(lock.as_str()).await?;
    apply!(transaction, postgres, operation, session, object, batch)
}

pub(super) async fn apply_mysql(
    connection: &mut sqlx::MySqlConnection,
    operation: &Operation,
    session: Option<&Session>,
) -> Result<u64> {
    let (object, batch) = target(operation, session)?;
    let mut transaction = connection.begin().await?;
    // Pin the table definition before checking the transactional engine.
    let lock = format!(
        "SELECT * FROM {} WHERE FALSE",
        quote(Engine::Mysql, object)?
    );
    transaction.execute(lock.as_str()).await?;
    apply!(transaction, mysql, operation, session, object, batch)
}

#[cfg(test)]
mod tests;
