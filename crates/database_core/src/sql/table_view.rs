use super::{export::Rejected, quote};
use crate::{Engine, MAX_CELL, MAX_ROWS, Operation, Page, Request, Session};
use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};
use sqlx::Executor as _;
use std::collections::HashMap;
use std::sync::{Arc, Weak, atomic::AtomicBool};
use uuid::Uuid;

const INVALID: Rejected = Rejected("Invalid table view");
const VALUE: Rejected = Rejected("Check the filter value and column type");
pub(super) const CHANGED: Rejected = Rejected("Result columns changed. Run the query again.");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterOperator {
    Equal,
    NotEqual,
    Contains,
    StartsWith,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    IsNull,
    IsNotNull,
}

#[derive(Clone, PartialEq, Eq)]
pub struct TableFilter {
    pub column: String,
    pub operator: FilterOperator,
    pub value: String,
}

impl std::fmt::Debug for TableFilter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TableFilter")
            .field("column", &self.column)
            .field("operator", &self.operator)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSort {
    pub column: String,
    pub descending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableView {
    pub filters: Vec<TableFilter>,
    pub sort: Vec<TableSort>,
    pub page_size: usize,
}

impl Default for TableView {
    fn default() -> Self {
        Self {
            filters: Vec::new(),
            sort: Vec::new(),
            page_size: MAX_ROWS,
        }
    }
}

impl TableView {
    pub(crate) fn validate(&self, offset: u64) -> Result<()> {
        ensure!(
            matches!(self.page_size, 25 | 50 | 100 | 200)
                && self.page_size <= MAX_ROWS
                && i64::try_from(offset).is_ok()
                && self.filters.len() <= 4
                && self.sort.len() <= 3,
            INVALID
        );
        for filter in &self.filters {
            super::validate_identifier(&filter.column).map_err(|_| INVALID)?;
            ensure!(
                filter.value.len() <= MAX_CELL
                    && !filter.value.contains('\0')
                    && (!filter.is_null_test() || filter.value.is_empty()),
                VALUE
            );
        }
        for (index, sort) in self.sort.iter().enumerate() {
            super::validate_identifier(&sort.column).map_err(|_| INVALID)?;
            ensure!(
                !self
                    .sort
                    .iter()
                    .take(index)
                    .any(|previous| previous.column == sort.column),
                INVALID
            );
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Origin {
    session: Uuid,
    result: Uuid,
    active: Weak<AtomicBool>,
    pub(super) object: String,
    pub(super) view: TableView,
    schema: [u8; 32],
    metadata: Vec<(String, bool, bool)>,
}

impl std::fmt::Debug for Origin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Origin").finish_non_exhaustive()
    }
}

impl Origin {
    /// The type and key roles follow the SELECT ordinal, including duplicate labels.
    pub fn column_metadata(&self, column: usize) -> Option<(&str, bool, bool)> {
        self.metadata
            .get(column)
            .map(|(kind, primary, foreign)| (kind.as_str(), *primary, *foreign))
    }

    pub(super) fn check(session: &Session, operation: &Operation, page: &Page) -> Result<()> {
        match (&page.table_origin, &page.table_view) {
            (None, None)
                if !session.source().engine.is_sql()
                    || !matches!(operation, Operation::Browse { .. }) =>
            {
                Ok(())
            }
            (Some(origin), Some(view))
                if session.id == origin.session
                    && page.result_id == Some(origin.result)
                    && origin.active.ptr_eq(&Arc::downgrade(&session.active))
                    && matches!(operation, Operation::Browse{object,..} if object == &origin.object)
                    && view == &origin.view =>
            {
                Ok(())
            }
            _ => bail!(CHANGED),
        }
    }

    pub(super) fn same_relation(&self, other: &Self) -> bool {
        self.session == other.session
            && self.active.ptr_eq(&other.active)
            && self.object == other.object
            && self.view == other.view
            && self.schema == other.schema
    }

    pub(super) fn check_schema(&self, plan: &Plan) -> Result<()> {
        ensure!(self.schema == plan.schema, CHANGED);
        Ok(())
    }
}

impl Request {
    /// Count a previously browsed table with the same filters, never arbitrary query text.
    pub async fn count_table(
        mut self,
        secret: zeroize::Zeroizing<String>,
        page: &Page,
    ) -> Result<u64> {
        Origin::check(&self.session, &self.operation, page)?;
        let origin = page.table_origin.as_ref().context("Missing table origin")?;
        self.count_origin = Some(Box::new(origin.clone()));
        let count = self.browse_table(secret, origin.view.clone()).await?;
        count
            .rows
            .first()
            .and_then(|row| row.first()?.as_ref()?.parse::<u64>().ok())
            .context("Could not count rows")
    }
}

impl TableFilter {
    fn is_null_test(&self) -> bool {
        matches!(
            self.operator,
            FilterOperator::IsNull | FilterOperator::IsNotNull
        )
    }

    fn binding(&self, engine: Engine, kind: &str) -> Result<String> {
        // SQLite stores TRUE and FALSE as integers. Binding the keyword as text makes both
        // stored values compare unequal, including the one the user asked to exclude.
        if engine == Engine::Sqlite
            && (kind.eq_ignore_ascii_case("bool") || kind.eq_ignore_ascii_case("boolean"))
            && !matches!(
                self.operator,
                FilterOperator::Contains | FilterOperator::StartsWith
            )
        {
            return match self.value.to_ascii_lowercase().as_str() {
                "1" | "true" => Ok("1".to_owned()),
                "0" | "false" => Ok("0".to_owned()),
                _ => bail!(VALUE),
            };
        }
        Ok(self.value.clone())
    }

    fn condition(&self, engine: Engine, kind: &str, index: usize) -> Result<String> {
        use FilterOperator::*;
        let column = quote(engine, &self.column)?;
        let operator = match self.operator {
            IsNull => return Ok(format!("{column} IS NULL")),
            IsNotNull => return Ok(format!("{column} IS NOT NULL")),
            Equal => "=",
            NotEqual => "<>",
            Greater => ">",
            GreaterEqual => ">=",
            Less => "<",
            LessEqual => "<=",
            Contains | StartsWith => "",
        };
        let parameter = match engine {
            Engine::Sqlite => "?".to_owned(),
            Engine::Postgres => format!("pg_catalog.current_setting('luma.filter{index}')"),
            Engine::Mysql | Engine::Mariadb => format!("@luma_filter{index}"),
            _ => bail!(INVALID),
        };
        if matches!(self.operator, Contains | StartsWith) {
            let position = match engine {
                Engine::Sqlite => format!("instr(CAST({column} AS TEXT), {parameter})"),
                Engine::Postgres => format!("pg_catalog.strpos({column}::text, {parameter})"),
                Engine::Mysql | Engine::Mariadb => format!(
                    "LOCATE(CAST(CONVERT({parameter} USING utf8mb4) AS BINARY), CAST(CONVERT({column} USING utf8mb4) AS BINARY))"
                ),
                _ => bail!(INVALID),
            };
            return Ok(format!(
                "{position} {}",
                if self.operator == Contains {
                    "> 0"
                } else {
                    "= 1"
                }
            ));
        }
        // SQLite may otherwise match every number below a non-numeric string. Only validate
        // the lexical form here, keeping the original literal for exact database arithmetic.
        let base_type = kind
            .split(['(', ' '])
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if super::is_numeric(&base_type) && base_type != "BOOLEAN" {
            ensure!(self.value.parse::<f64>().is_ok_and(f64::is_finite), VALUE);
        }
        let parameter = match engine {
            Engine::Postgres => {
                let datatype = match kind {
                    "int2" | "int4" | "int8" if self.value.parse::<i64>().is_ok() => "int8",
                    "int2" | "int4" | "int8" | "numeric" => "numeric",
                    "float4" => "float4",
                    "float8" => "float8",
                    "bool" => "bool",
                    "date" => "date",
                    "time" => "time",
                    "timetz" => "timetz",
                    "timestamp" => "timestamp",
                    "timestamptz" => "timestamptz",
                    "interval" => "interval",
                    "uuid" => "uuid",
                    "text" | "varchar" | "bpchar" | "name" => "text",
                    _ => bail!(VALUE),
                };
                format!("CAST({parameter} AS pg_catalog.{datatype})")
            }
            Engine::Mysql | Engine::Mariadb
                if matches!(
                    kind,
                    "bigint" | "int" | "mediumint" | "smallint" | "tinyint" | "decimal" | "numeric"
                ) =>
            {
                // MySQL compares a string to a number as DOUBLE, losing adjacent large integers.
                let unsigned = self.value.strip_prefix(['+', '-']).unwrap_or(&self.value);
                let (integer, fractional) = unsigned.split_once('.').unwrap_or((unsigned, ""));
                ensure!(
                    !(integer.is_empty() && fractional.is_empty())
                        && integer
                            .bytes()
                            .chain(fractional.bytes())
                            .all(|byte| byte.is_ascii_digit())
                        && integer.len() + fractional.len() <= 65
                        && fractional.len() <= 30,
                    VALUE
                );
                format!("CAST({parameter} AS DECIMAL(65,{}))", fractional.len())
            }
            _ => parameter,
        };
        Ok(format!("{column} {operator} {parameter}"))
    }
}

// name, native type, primary-key order, and attributes identifying this column and relation.
type Column = (String, String, i64, String, bool);

pub(super) struct Plan {
    pub(super) sql: String,
    pub(super) bindings: Vec<String>,
    pub(super) columns: Vec<String>,
    pub(super) count_sql: String,
    schema: [u8; 32],
    metadata: Vec<(String, bool, bool)>,
}

impl Plan {
    // Acquire the relation's read lock before inspecting columns, and keep it until the SELECT ends.
    fn probe(engine: Engine, object: &str) -> Result<String> {
        Ok(format!("SELECT * FROM {} LIMIT 0", quote(engine, object)?))
    }

    fn compile(
        engine: Engine,
        object: &str,
        options: &TableView,
        fields: Vec<Column>,
    ) -> Result<Self> {
        ensure!(!fields.is_empty() && fields.len() <= 512, CHANGED);
        let mut signature = Sha256::new();
        let mut columns = Vec::new();
        let mut keys = Vec::new();
        let mut metadata = Vec::with_capacity(fields.len());
        for (name, kind, key, identity, foreign) in &fields {
            metadata.push((kind.chars().take(64).collect(), *key > 0, *foreign));
            for part in [name, kind, identity] {
                signature.update(part.len().to_be_bytes());
                signature.update(part.as_bytes());
            }
            signature.update(key.to_be_bytes());
            columns.push(name.clone());
            if *key > 0 {
                keys.push((*key, name));
            }
        }
        keys.sort_by_key(|(position, _)| *position);
        let mut sql = format!("SELECT * FROM {}", quote(engine, object)?);
        let mut conditions = Vec::new();
        let mut bindings = Vec::new();
        for filter in &options.filters {
            let (_, kind, ..) = fields
                .iter()
                .find(|(name, ..)| name == &filter.column)
                .ok_or(CHANGED)?;
            conditions.push(filter.condition(engine, kind, bindings.len())?);
            if !filter.is_null_test() {
                bindings.push(filter.binding(engine, kind)?);
            }
        }
        let mut count_sql = format!("SELECT COUNT(*) FROM {}", quote(engine, object)?);
        if !conditions.is_empty() {
            let predicates = format!(" WHERE {}", conditions.join(" AND "));
            sql.push_str(&predicates);
            count_sql.push_str(&predicates);
        }
        let mut order = Vec::new();
        for sort in &options.sort {
            ensure!(columns.contains(&sort.column), CHANGED);
            let direction = if sort.descending { "DESC" } else { "ASC" };
            order.push(format!("{} {direction}", quote(engine, &sort.column)?));
        }
        for (_, key) in keys {
            if !options.sort.iter().any(|sort| &sort.column == key) {
                order.push(quote(engine, key)?);
            }
        }
        if !order.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&order.join(", "));
        }
        Ok(Self {
            sql,
            bindings,
            columns,
            count_sql,
            schema: signature.finalize().into(),
            metadata,
        })
    }

    pub(super) fn attach(
        &self,
        page: &mut Page,
        object: &str,
        request: &Request,
        view: &TableView,
    ) -> Result<()> {
        ensure!(page.columns == self.columns, CHANGED);
        page.table_view = Some(view.clone());
        page.table_origin = Some(Origin {
            session: request.session.id,
            result: request.id,
            active: Arc::downgrade(&request.session.active),
            object: object.to_owned(),
            view: view.clone(),
            schema: self.schema,
            metadata: self.metadata.clone(),
        });
        Ok(())
    }

    pub(super) async fn sqlite(
        connection: &mut sqlx::SqliteConnection,
        engine: Engine,
        object: &str,
        options: &TableView,
    ) -> Result<Self> {
        let fields = sqlx::query_as(
            "SELECT x.name, x.type, x.pk, CAST(s.schema_version AS TEXT),
                EXISTS(SELECT 1 FROM pragma_foreign_key_list(?1,'main') f WHERE f.[from]=x.name COLLATE NOCASE)
             FROM pragma_table_xinfo(?1,'main') x CROSS JOIN pragma_schema_version s
             WHERE x.hidden<>1 AND EXISTS (SELECT 1 FROM main.sqlite_schema
             WHERE name=?1 AND type IN ('table','view')) ORDER BY x.cid LIMIT 513",
        )
        .bind(object)
        .fetch_all(connection)
        .await?;
        Self::compile(engine, object, options, fields)
    }

    pub(super) async fn postgres(
        connection: &mut sqlx::PgConnection,
        engine: Engine,
        object: &str,
        options: &TableView,
    ) -> Result<Self> {
        connection
            .execute(Self::probe(engine, object)?.as_str())
            .await?;
        let fields = sqlx::query_as(
            "SELECT a.attname::text,
                CASE WHEN typ.typnamespace='pg_catalog'::regnamespace THEN typ.typname::text ELSE '' END,
                COALESCE(array_position(c.conkey, a.attnum),0)::bigint,
                concat_ws(':', t.oid, a.attnum, a.atttypid, a.atttypmod, a.attcollation),
                EXISTS(SELECT 1 FROM pg_catalog.pg_constraint fk WHERE fk.conrelid=t.oid
                    AND fk.contype='f' AND a.attnum=ANY(fk.conkey))
             FROM pg_catalog.pg_class t JOIN pg_catalog.pg_namespace n ON t.relnamespace=n.oid
             JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid
             JOIN pg_catalog.pg_type typ ON typ.oid=a.atttypid
             LEFT JOIN pg_catalog.pg_constraint c ON c.conrelid=t.oid AND c.contype='p'
             WHERE t.relname::text=$1 AND n.nspname=current_schema() AND pg_catalog.pg_table_is_visible(t.oid)
                AND t.relkind IN ('r','p','v','m','f') AND a.attnum>0 AND NOT a.attisdropped
             ORDER BY a.attnum LIMIT 513"
        ).bind(object).fetch_all(&mut *connection).await?;
        let mut plan = Self::compile(engine, object, options, fields)?;
        // SQLx returns binary rows when binding SELECT parameters. Set transaction-local values
        // separately to keep exact text for decimals, timestamps and driver-specific columns.
        for (index, value) in plan.bindings.drain(..).enumerate() {
            sqlx::query("SELECT pg_catalog.set_config($1, $2, true)")
                .bind(format!("luma.filter{index}"))
                .bind(value)
                .execute(&mut *connection)
                .await?;
        }
        Ok(plan)
    }

    pub(super) async fn mysql(
        connection: &mut sqlx::MySqlConnection,
        engine: Engine,
        object: &str,
        options: &TableView,
    ) -> Result<Self> {
        connection
            .execute(Self::probe(engine, object)?.as_str())
            .await?;
        let fields: Vec<(String,String,i64,String,Option<String>, Option<String>, bool)> = sqlx::query_as(
            "SELECT CONVERT(c.COLUMN_NAME USING utf8mb4) COLLATE utf8mb4_general_ci,
                CONVERT(LOWER(c.DATA_TYPE) USING utf8mb4) COLLATE utf8mb4_general_ci,
                CAST(COALESCE(k.SEQ_IN_INDEX,0) AS SIGNED),
                CONVERT(CONCAT_WS(':',t.TABLE_TYPE,t.CREATE_TIME,c.COLUMN_TYPE,c.COLLATION_NAME) USING utf8mb4) COLLATE utf8mb4_general_ci,
                CONVERT(c.CHARACTER_SET_NAME USING utf8mb4) COLLATE utf8mb4_general_ci,
                CONVERT(c.COLLATION_NAME USING utf8mb4) COLLATE utf8mb4_general_ci,
                EXISTS(SELECT 1 FROM information_schema.KEY_COLUMN_USAGE f
                    WHERE f.TABLE_SCHEMA=c.TABLE_SCHEMA AND f.TABLE_NAME=c.TABLE_NAME
                    AND BINARY f.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY f.TABLE_NAME=BINARY c.TABLE_NAME
                    AND BINARY f.COLUMN_NAME=BINARY c.COLUMN_NAME AND f.REFERENCED_TABLE_NAME IS NOT NULL)
             FROM information_schema.COLUMNS c
             JOIN information_schema.TABLES t ON t.TABLE_SCHEMA=c.TABLE_SCHEMA AND t.TABLE_NAME=c.TABLE_NAME
                AND BINARY t.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY t.TABLE_NAME=BINARY c.TABLE_NAME
             LEFT JOIN information_schema.STATISTICS k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
                AND BINARY k.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY k.TABLE_NAME=BINARY c.TABLE_NAME
                AND k.INDEX_NAME='PRIMARY' AND BINARY k.COLUMN_NAME=BINARY c.COLUMN_NAME
             WHERE c.TABLE_SCHEMA=DATABASE() AND c.TABLE_NAME=?
                AND BINARY c.TABLE_SCHEMA=BINARY DATABASE() AND BINARY c.TABLE_NAME=BINARY ?
                AND c.EXTRA NOT LIKE '%INVISIBLE%'
             ORDER BY c.ORDINAL_POSITION LIMIT 513"
        ).bind(object).bind(object).fetch_all(&mut *connection).await?;
        let mut encodings = HashMap::new();
        let fields = fields
            .into_iter()
            .map(|(name, kind, key, identity, charset, collation, foreign)| {
                if let (Some(charset), Some(collation)) = (charset, collation) {
                    encodings.insert(name.clone(), (charset, collation));
                }
                (name, kind, key, identity, foreign)
            })
            .collect();
        let mut plan = Self::compile(engine, object, options, fields)?;
        // Keep the indexed column unmodified and give the parameter the column's collation.
        // This connection is private to this read. Binding SET leaves SELECT in text protocol.
        let parameters = options
            .filters
            .iter()
            .filter(|filter| !filter.is_null_test());
        for (index, (filter, value)) in parameters.zip(plan.bindings.drain(..)).enumerate() {
            let encoding = encodings.get(&filter.column);
            let variable = format!("@luma_filter{index}");
            let expression = if let Some((charset, collation)) = encoding {
                ensure!(
                    [charset, collation].iter().all(|token| {
                        (1..=64).contains(&token.len())
                            && token
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    }),
                    CHANGED
                );
                format!("CONVERT(? USING {charset}) COLLATE {collation}")
            } else {
                "?".to_owned()
            };
            sqlx::query(&format!("SET {variable} = {expression}"))
                .bind(&value)
                .execute(&mut *connection)
                .await?;
            if encoding.is_some_and(|(charset, _)| charset != "utf8mb4") {
                // Non-Unicode character sets may silently replace unrepresentable input with '?'.
                let converted = sqlx::query_scalar::<_, String>(&format!(
                    "SELECT CONVERT({variable} USING utf8mb4) COLLATE utf8mb4_general_ci"
                ))
                .fetch_one(&mut *connection)
                .await?;
                ensure!(converted == value, VALUE);
            }
        }
        Ok(plan)
    }
}

macro_rules! fetch {
    ($connection:ident, $plan:ident) => {{
        if $plan.bindings.is_empty() {
            $connection.fetch($plan.sql.as_str())
        } else {
            let mut query = sqlx::query(&$plan.sql);
            for value in &$plan.bindings {
                query = query.bind(value);
            }
            query.fetch(&mut $connection)
        }
    }};
}
pub(super) use fetch;

#[cfg(test)]
pub(super) mod tests;
