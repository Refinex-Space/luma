mod postgres;

use super::{headers, is_binary, mysql_cell, open_mysql, open_postgres, postgres_cell, quote};
use crate::{Engine, MAX_BYTES, MAX_CELL, MAX_ROWS, Operation, Page, Session, Source};
use anyhow::{Result, bail, ensure};
use futures::{TryStreamExt, stream::BoxStream};
use sqlx::{Either, Executor, MySqlConnection, Row, TypeInfo, ValueRef, mysql::MySqlRow};
use std::{fmt, sync::Arc};
use uuid::Uuid;

const MAX_PARAMETERS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rejected(&'static str);

impl fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for Rejected {}

const UNAVAILABLE: Rejected = Rejected("Cannot verify a unique routine signature and definition");
const UNSUPPORTED: Rejected = Rejected(
    "Unsupported routine signature. Use up to 128 simple IN, OUT or INOUT parameters without defaults",
);
const CHANGED: Rejected = Rejected("Routine or session changed. Reload the parameters");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    In,
    Out,
    InOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    name: String,
    datatype: String,
    mode: Mode,
    oid: Option<sqlx::postgres::types::Oid>,
}

impl Parameter {
    fn new(name: String, datatype: String, mode: Mode) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && safe_text(&name)
                && !datatype.is_empty()
                && datatype.len() <= 256
                && safe_text(&datatype),
            UNSUPPORTED
        );
        Ok(Self {
            name,
            datatype,
            mode,
            oid: None,
        })
    }

    pub fn mode(&self) -> &'static str {
        match self.mode {
            Mode::In => "IN",
            Mode::Out => "OUT",
            Mode::InOut => "INOUT",
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn datatype(&self) -> &str {
        &self.datatype
    }

    pub fn takes_input(&self) -> bool {
        self.mode != Mode::Out
    }

    fn is_output(&self) -> bool {
        self.mode != Mode::In
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutineSignature {
    session: Uuid,
    source: Uuid,
    engine: Engine,
    database: String,
    schema: String,
    name: String,
    kind: String,
    revision: String,
    overloaded: bool,
    parameters: Vec<Parameter>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct RoutineCall {
    signature: Arc<RoutineSignature>,
    arguments: Vec<Option<String>>,
}

impl fmt::Debug for RoutineCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RoutineCall")
            .finish_non_exhaustive()
    }
}

fn safe_text(value: &str) -> bool {
    !value.chars().any(|character| {
        character.is_control()
            || matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

pub(super) fn check_target(source: &Source, name: &str, kind: &str) -> Result<()> {
    ensure!(
        matches!(
            source.engine,
            Engine::Postgres | Engine::Mysql | Engine::Mariadb
        ) && !source.lists_databases(),
        "Routines are not supported by this data source"
    );
    ensure!(
        !source.production && !source.read_only,
        "This data source is read-only"
    );
    ensure!(
        matches!(kind.to_ascii_uppercase().as_str(), "FUNCTION" | "PROCEDURE")
            && !name.is_empty()
            && name.len() <= 512
            && safe_text(name),
        UNAVAILABLE
    );
    Ok(())
}

impl RoutineSignature {
    fn new(
        session: &Session,
        name: &str,
        kind: &str,
        schema: String,
        revision: String,
    ) -> Result<Self> {
        let source = session.source();
        ensure!(
            safe_text(&schema) && !schema.is_empty() && !revision.is_empty(),
            UNAVAILABLE
        );
        Ok(Self {
            session: session.id,
            source: source.id,
            engine: source.engine,
            database: database(source).to_owned(),
            schema,
            name: name.to_owned(),
            kind: kind.to_owned(),
            revision,
            overloaded: false,
            parameters: Vec::new(),
        })
    }

    pub fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }

    fn inputs(&self) -> impl Iterator<Item = &Parameter> {
        self.parameters
            .iter()
            .filter(|parameter| parameter.takes_input())
    }

    fn outputs(&self) -> impl Iterator<Item = &Parameter> {
        self.parameters
            .iter()
            .filter(|parameter| parameter.is_output())
    }

    pub fn input_signature(&self) -> String {
        let types = self
            .inputs()
            .map(Parameter::datatype)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}({types})", self.name)
    }

    pub fn call(self: &Arc<Self>, arguments: Vec<Option<String>>) -> Result<Operation> {
        ensure!(
            arguments.len() == self.inputs().count()
                && arguments
                    .iter()
                    .flatten()
                    .all(|value| value.len() <= MAX_CELL && safe_text(value))
                && arguments.iter().flatten().map(String::len).sum::<usize>() <= MAX_CELL,
            "Invalid or oversized routine arguments"
        );
        Ok(Operation::CallRoutine(RoutineCall {
            signature: self.clone(),
            arguments,
        }))
    }

    fn qualified(&self) -> Result<String> {
        Ok(format!(
            "{}.{}",
            quote(self.engine, &self.schema)?,
            quote(self.engine, &self.name)?
        ))
    }
}

fn database(source: &Source) -> &str {
    if source.engine == Engine::Postgres && source.database.is_empty() {
        &source.user
    } else {
        &source.database
    }
}

impl RoutineCall {
    pub(crate) fn name(&self) -> &str {
        &self.signature.name
    }

    pub(super) fn check_source(&self, source: &Source) -> Result<()> {
        let signature = &self.signature;
        check_target(source, &signature.name, &signature.kind)?;
        ensure!(
            signature.source == source.id
                && signature.engine == source.engine
                && signature.database == database(source),
            CHANGED
        );
        Ok(())
    }

    pub(crate) fn check_session(&self, session: &Session) -> Result<()> {
        ensure!(
            session.active() && self.signature.session == session.id,
            CHANGED
        );
        Ok(())
    }

    pub fn preview(&self) -> Result<String> {
        let signature = &self.signature;
        let mut parameters = Vec::new();
        let mut arguments = self.arguments.iter();
        for parameter in signature.parameters() {
            let mut description = format!(
                "{} {} {}",
                parameter.mode(),
                quote(signature.engine, parameter.name())?,
                parameter.datatype()
            );
            if parameter.takes_input() {
                description.push_str(" = ");
                description.push_str(&serde_json::to_string(
                    arguments.next().ok_or(UNAVAILABLE)?,
                )?);
            }
            parameters.push(description);
        }
        let location = if signature.engine == Engine::Postgres {
            format!("{} / ", quote(signature.engine, &signature.database)?)
        } else {
            String::new()
        };
        Ok(format!(
            "{} {location}{}({})",
            signature.kind,
            signature.qualified()?,
            parameters.join(",\n")
        ))
    }

    fn statement(&self) -> Result<String> {
        let signature = &self.signature;
        if signature.engine == Engine::Postgres {
            return postgres::statement(signature);
        }
        let placeholders = signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, parameter)| {
                if parameter.is_output() {
                    format!("@luma_out_{index}")
                } else {
                    "?".to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let expression = format!("{}({placeholders})", signature.qualified()?);
        Ok(match signature.kind.as_str() {
            "PROCEDURE" => format!("CALL {expression}"),
            "FUNCTION" if signature.outputs().next().is_some() => {
                format!("SET @luma_result = {expression}")
            }
            "FUNCTION" => format!("SELECT {expression} AS result"),
            _ => bail!(UNAVAILABLE),
        })
    }
}

fn mysql_type(datatype: &str) -> bool {
    matches!(
        datatype.to_ascii_lowercase().as_str(),
        "int"
            | "smallint"
            | "tinyint"
            | "mediumint"
            | "bigint"
            | "float"
            | "double"
            | "decimal"
            | "varchar"
            | "char"
            | "text"
            | "tinytext"
            | "mediumtext"
            | "longtext"
            | "timestamp"
            | "date"
            | "time"
            | "datetime"
            | "json"
    )
}

async fn mysql_signature(
    connection: &mut MySqlConnection,
    session: &Session,
    name: &str,
    kind: &str,
) -> Result<RoutineSignature> {
    let supports_defaults = sqlx::query(
        "SELECT 1 FROM information_schema.COLUMNS
        WHERE TABLE_SCHEMA='information_schema' AND TABLE_NAME='PARAMETERS'
        AND COLUMN_NAME='PARAMETER_DEFAULT'",
    )
    .fetch_optional(&mut *connection)
    .await?
    .is_some();
    let default = if supports_defaults {
        "p.PARAMETER_DEFAULT"
    } else {
        "NULL"
    };
    let statement = format!(
        "SELECT DATABASE(), r.ROUTINE_SCHEMA, r.ROUTINE_NAME,
        IF(r.ROUTINE_DEFINITION IS NULL, NULL, SHA2(CONCAT_WS(CHAR(0), r.ROUTINE_DEFINITION,
            r.DEFINER, r.SECURITY_TYPE, r.SQL_MODE, r.CREATED, r.LAST_ALTERED, r.DTD_IDENTIFIER,
            r.CHARACTER_SET_CLIENT, r.COLLATION_CONNECTION, r.DATABASE_COLLATION), 256)),
        CAST(p.ORDINAL_POSITION AS CHAR), p.PARAMETER_MODE, p.PARAMETER_NAME, p.DATA_TYPE,
        p.DTD_IDENTIFIER, {default}, r.DATA_TYPE, p.CHARACTER_SET_NAME, p.COLLATION_NAME
        FROM information_schema.ROUTINES r
        LEFT JOIN information_schema.PARAMETERS p ON r.ROUTINE_SCHEMA=p.SPECIFIC_SCHEMA
            AND r.SPECIFIC_NAME=p.SPECIFIC_NAME AND r.ROUTINE_TYPE=p.ROUTINE_TYPE
            AND p.ORDINAL_POSITION>0
        WHERE r.ROUTINE_SCHEMA=DATABASE() AND r.ROUTINE_NAME=? AND r.ROUTINE_TYPE=?
        ORDER BY p.ORDINAL_POSITION LIMIT {}",
        MAX_PARAMETERS + 1
    );
    let rows = sqlx::query(&statement)
        .bind(name)
        .bind(kind)
        .fetch_all(connection)
        .await?;
    let row = rows.first().ok_or(UNAVAILABLE)?;
    let schema = row.try_get_unchecked::<&str, _>(1)?;
    ensure!(
        schema == database(session.source())
            && row.try_get_unchecked::<&str, _>(0)? == schema
            && row.try_get_unchecked::<&str, _>(2)? == name,
        UNAVAILABLE
    );
    let revision = row
        .try_get_unchecked::<Option<String>, _>(3)?
        .ok_or(UNAVAILABLE)?;
    if kind == "FUNCTION" {
        ensure!(
            row.try_get_unchecked::<Option<&str>, _>(10)?
                .is_some_and(mysql_type),
            UNSUPPORTED
        );
    }
    let mut signature =
        RoutineSignature::new(session, name, kind, schema.to_owned(), revision.clone())?;
    ensure!(rows.len() <= MAX_PARAMETERS, UNSUPPORTED);
    for (index, row) in rows.iter().enumerate() {
        let Some(position) = row.try_get_unchecked::<Option<&str>, _>(4)? else {
            ensure!(rows.len() == 1, UNAVAILABLE);
            break;
        };
        ensure!(
            position.parse::<usize>()? == index + 1
                && row.try_get_unchecked::<&str, _>(2)? == name
                && row.try_get_unchecked::<&str, _>(3)? == revision,
            UNAVAILABLE
        );
        ensure!(row.try_get_raw(9)?.is_null(), UNSUPPORTED);
        let mode = match row.try_get_unchecked::<Option<&str>, _>(5)? {
            Some("IN") => Mode::In,
            Some("OUT") => Mode::Out,
            Some("INOUT") => Mode::InOut,
            _ => bail!(UNSUPPORTED),
        };
        let parameter = row
            .try_get_unchecked::<Option<String>, _>(6)?
            .ok_or(UNSUPPORTED)?;
        ensure!(
            mysql_type(row.try_get_unchecked::<&str, _>(7)?),
            UNSUPPORTED
        );
        let definition = row.try_get_unchecked::<String, _>(8)?;
        for field in [10, 11, 12] {
            signature.revision.push('/');
            signature.revision.push_str(
                row.try_get_unchecked::<Option<&str>, _>(field)?
                    .unwrap_or_default(),
            );
        }
        signature
            .parameters
            .push(Parameter::new(parameter, definition, mode)?);
    }
    Ok(signature)
}

// Prepared MySQL statements return numeric fields in binary protocol, unlike raw console queries.
fn mysql_result(row: &MySqlRow, index: usize) -> Result<String> {
    let value = row.try_get_raw(index)?;
    let kind = value.type_info();
    Ok(match kind.name() {
        "FLOAT" => row.try_get::<f32, _>(index)?.to_string(),
        "DOUBLE" => row.try_get::<f64, _>(index)?.to_string(),
        "BOOLEAN" | "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            row.try_get_unchecked::<i64, _>(index)?.to_string()
        }
        name if name.ends_with(" UNSIGNED") || name == "YEAR" => {
            row.try_get_unchecked::<u64, _>(index)?.to_string()
        }
        "TIME" => row
            .try_get::<sqlx::mysql::types::MySqlTime, _>(index)?
            .to_string(),
        "DATE" | "DATETIME" | "TIMESTAMP" => {
            let bytes = row.try_get_unchecked::<&[u8], _>(index)?;
            mysql_date(bytes, kind.name() == "DATE")?
        }
        _ => mysql_cell(row, index)?,
    })
}

// SQLx retains the length byte for binary dates. MySQL also permits dates with zero parts.
fn mysql_date(bytes: &[u8], date_only: bool) -> Result<String> {
    let (date, clock) = match bytes {
        [0] => ("0000-00-00".to_owned(), &[][..]),
        [length, low, high, month, day, clock @ ..] if *length as usize + 1 == bytes.len() => {
            let year = u16::from_le_bytes([*low, *high]);
            (format!("{year:04}-{month:02}-{day:02}"), clock)
        }
        _ => bail!("Invalid binary date"),
    };
    if date_only {
        ensure!(clock.is_empty(), "Invalid binary date");
        return Ok(date);
    }
    match clock {
        [] => Ok(format!("{date} 00:00:00")),
        [hours, minutes, seconds, fraction @ ..] => {
            let time = format!("{date} {hours:02}:{minutes:02}:{seconds:02}");
            if fraction.is_empty() {
                return Ok(time);
            }
            let micros = u32::from_le_bytes(fraction.try_into()?);
            ensure!(micros < 1_000_000, "Invalid binary timestamp");
            Ok(format!("{time}.{micros:06}"))
        }
        _ => bail!("Invalid binary timestamp"),
    }
}

async fn results<R: Row, T>(
    mut stream: BoxStream<'_, sqlx::Result<Either<T, R>>>,
    affected: fn(T) -> u64,
    cell: fn(&R, usize) -> Result<String>,
) -> Result<Page>
where
    usize: sqlx::ColumnIndex<R>,
{
    let mut page = Page::default();
    let mut complete = false;
    // Drain every result, including errors raised after a SELECT in a procedure.
    while let Some(item) = stream.try_next().await? {
        let row = match item {
            Either::Left(done) => {
                page.affected = page.affected.saturating_add(affected(done));
                complete = true;
                continue;
            }
            Either::Right(row) => row,
        };
        if complete || page.rows.len() >= MAX_ROWS {
            page.truncated = true;
            continue;
        }
        if page.columns.is_empty() {
            page.columns = headers(row.columns())?;
        }
        ensure!(page.columns.len() == row.len(), "Column count changed");
        let mut bytes = 0;
        let mut values = Vec::with_capacity(row.len());
        for index in 0..row.len() {
            let raw = row.try_get_raw(index)?;
            if raw.is_null() {
                values.push(None);
                continue;
            }
            let value = cell(&row, index)?;
            bytes += value.len();
            if bytes > MAX_BYTES {
                page.truncated = true;
                complete = true;
                break;
            }
            if is_binary(raw.type_info().name()) && value.ends_with('…') {
                page.truncated = true;
            }
            values.push(Some(value));
        }
        if !complete && !page.push(values) {
            complete = true;
        }
    }
    Ok(page)
}

async fn invoke_mysql(
    connection: &mut MySqlConnection,
    session: &Session,
    call: &RoutineCall,
) -> Result<Page> {
    let signature = &call.signature;
    let statement = call.statement()?;
    let mut query = sqlx::query(&statement);
    let mut input = call.arguments.iter();
    let mut assignments = Vec::new();
    let mut outputs = Vec::new();
    let mut inout = Vec::new();
    for (index, parameter) in signature.parameters().iter().enumerate() {
        let variable = format!("@luma_out_{index}");
        match parameter.mode {
            Mode::In => query = query.bind(input.next().ok_or(UNAVAILABLE)?.as_deref()),
            Mode::InOut => {
                assignments.push(format!("{variable} = ?"));
                inout.push(input.next().ok_or(UNAVAILABLE)?.as_deref());
            }
            Mode::Out => assignments.push(format!("{variable} = NULL")),
        }
        if parameter.is_output() {
            outputs.push(format!("CAST({variable} AS CHAR CHARACTER SET utf8mb4)"));
        }
    }
    if !assignments.is_empty() {
        let initialize = format!("SET {}", assignments.join(", "));
        let mut setup = sqlx::query(&initialize);
        for value in inout {
            setup = setup.bind(value);
        }
        setup.execute(&mut *connection).await?;
    }
    call.check_session(session)?;
    let mut page = results(
        connection.fetch_many(query),
        |done| done.rows_affected(),
        mysql_result,
    )
    .await?;
    if !outputs.is_empty() {
        // MariaDB functions with OUT parameters can only be invoked through SET.
        if signature.kind == "FUNCTION" {
            page = results(
                connection.fetch_many(
                    "SELECT CAST(@luma_result AS CHAR CHARACTER SET utf8mb4) AS result",
                ),
                |_| 0,
                super::mysql_metadata_cell,
            )
            .await?;
        }
        let read = format!("SELECT {}", outputs.join(", "));
        let mut output = results(
            connection.fetch_many(read.as_str()),
            |_| 0,
            super::mysql_metadata_cell,
        )
        .await?;
        ensure!(
            output.columns.len() == outputs.len(),
            "Unexpected output columns"
        );
        output.columns = signature
            .outputs()
            .map(|parameter| parameter.name.clone())
            .collect();
        output.routine = Some(call.signature.clone());
        page.routine_output = Some(Box::new(output));
    }
    Ok(page)
}

fn signature_page(choices: Vec<Arc<RoutineSignature>>) -> Page {
    let routine = choices
        .first()
        .filter(|signature| !signature.overloaded && choices.len() == 1)
        .cloned();
    Page {
        routine,
        routine_signatures: choices,
        ..Page::default()
    }
}

pub(crate) async fn execute(
    session: &Session,
    secret: &str,
    operation: &Operation,
) -> Result<Page> {
    let source = session.source();
    source.risk(operation)?;
    let (name, kind, call) = match operation {
        Operation::RoutineSignature { name, kind } => (name, kind.to_ascii_uppercase(), None),
        Operation::CallRoutine(call) => (
            &call.signature.name,
            call.signature.kind.clone(),
            Some(call),
        ),
        _ => bail!(UNAVAILABLE),
    };
    let endpoint = crate::transport::open(source).await?;
    let mut result = match source.engine {
        Engine::Postgres => {
            let mut connection = open_postgres(&endpoint, secret, "Luma Database").await?;
            if call.is_none() {
                connection.execute("BEGIN READ ONLY").await?;
            }
            let choices = postgres::signatures(&mut connection, session, name, &kind).await?;
            let Some(call) = call else {
                return Ok(signature_page(choices));
            };
            ensure!(
                choices
                    .iter()
                    .filter(|signature| **signature == call.signature)
                    .count()
                    == 1,
                CHANGED
            );
            postgres::invoke(&mut connection, session, call).await?
        }
        Engine::Mysql | Engine::Mariadb => {
            let mut connection = open_mysql(&endpoint, secret).await?;
            connection
                .execute(if source.engine == Engine::Mariadb {
                    "SET SESSION max_statement_time = 14"
                } else {
                    "SET SESSION max_execution_time = 14000"
                })
                .await?;
            if call.is_none() {
                connection.execute("START TRANSACTION READ ONLY").await?;
            }
            let signature = mysql_signature(&mut connection, session, name, &kind).await?;
            let Some(call) = call else {
                return Ok(signature_page(vec![Arc::new(signature)]));
            };
            ensure!(signature == *call.signature, CHANGED);
            invoke_mysql(&mut connection, session, call).await?
        }
        _ => bail!(UNAVAILABLE),
    };
    result.routine = call.map(|call| call.signature.clone());
    Ok(result)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{Actor, Grant, Request, Risk, SqlConsole};
    use anyhow::Context as _;
    use zeroize::Zeroizing;

    fn agent() -> Actor {
        Actor::Agent {
            thread: 1,
            call: Uuid::new_v4(),
        }
    }

    #[test]
    fn output_modes_keep_values_out_of_sql_and_out_only_fields_out_of_inputs() -> Result<()> {
        let mut signature = RoutineSignature {
            session: Uuid::new_v4(),
            source: Uuid::new_v4(),
            engine: Engine::Postgres,
            database: "luma".into(),
            schema: "public".into(),
            name: "calculate".into(),
            kind: "PROCEDURE".into(),
            revision: "stamp".into(),
            overloaded: true,
            parameters: vec![
                Parameter::new("result".into(), "int8".into(), Mode::Out)?,
                Parameter::new("start".into(), "int8".into(), Mode::InOut)?,
                Parameter::new("label".into(), "text".into(), Mode::In)?,
            ],
        };
        let inspect = |signature: RoutineSignature| -> Result<RoutineCall> {
            let signature = Arc::new(signature);
            assert!(signature.call(vec![None; 3]).is_err());
            let Operation::CallRoutine(call) =
                signature.call(vec![None, Some("data');".into())])?
            else {
                bail!("Expected routine call")
            };
            assert!(!call.statement()?.contains("data"));
            assert!(call.preview()?.contains("data');"));
            Ok(call)
        };
        let procedure = inspect(signature.clone())?;
        assert_eq!(signature.input_signature(), "calculate(int8, text)");
        assert_eq!(
            procedure.statement()?,
            "CALL \"public\".\"calculate\"(NULL::pg_catalog.int8, $1::pg_catalog.text::pg_catalog.int8, $2::pg_catalog.text::pg_catalog.text)"
        );
        assert!(
            procedure
                .preview()?
                .contains("OUT \"result\" int8,\nINOUT \"start\" int8 = null")
        );
        signature.kind = "FUNCTION".into();
        let function = inspect(signature.clone())?;
        let sql = function.statement()?;
        assert!(!sql.contains("NULL"));
        assert_eq!(sql.matches("calculate").count(), 1);
        assert!(sql.contains("r.c0::pg_catalog.text, r.c1::pg_catalog.text"));
        signature.engine = Engine::Mysql;
        signature.kind = "PROCEDURE".into();
        assert_eq!(
            inspect(signature)?.statement()?,
            "CALL `public`.`calculate`(@luma_out_0, @luma_out_1, ?)"
        );
        Ok(())
    }

    #[tokio::test]
    async fn result_preview_drains_late_errors_and_limits_the_first_set() -> Result<()> {
        use sqlx::Connection as _;
        let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
        let query = format!(
            "WITH RECURSIVE sequence(n) AS (VALUES(1) UNION ALL
            SELECT n+1 FROM sequence WHERE n <= {MAX_ROWS}) SELECT n FROM sequence"
        );
        let page = results(
            connection.fetch_many(query.as_str()),
            |done| done.rows_affected(),
            super::super::sqlite_cell,
        )
        .await?;
        assert!(page.truncated);
        assert_eq!(page.rows.len(), MAX_ROWS);
        let page = results(
            connection.fetch_many("SELECT 1; SELECT 2"),
            |done| done.rows_affected(),
            super::super::sqlite_cell,
        )
        .await?;
        assert!(page.truncated);
        assert_eq!(page.rows, [[Some("1".to_owned())]]);
        let failure = results(
            connection.fetch_many("SELECT 1; SELECT 2 FROM missing"),
            |done| done.rows_affected(),
            super::super::sqlite_cell,
        )
        .await;
        assert!(failure.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn routine_calls_require_a_user_session_and_one_write_approval() -> Result<()> {
        let source = Source {
            id: Uuid::new_v4(),
            name: "local".into(),
            engine: Engine::Postgres,
            host: "127.0.0.1".into(),
            port: 5432,
            user: "luma".into(),
            database: String::new(),
            tls: false.into(),
            route: Default::default(),
            read_only: false,
            production: false,
            ca_cert: String::new(),
        };
        let directory = tempfile::tempdir()?;
        let session = Session::new(source.clone(), Grant::Data);
        let audit = directory.path().join("audit");
        let mut signature = RoutineSignature::new(
            &session,
            "test\"fn",
            "FUNCTION",
            "private".into(),
            "stamp".into(),
        )?;
        signature
            .parameters
            .push(Parameter::new("input".into(), "text".into(), Mode::In)?);
        let signature = Arc::new(signature);
        let parameter = "'); SELECT 1; --";
        let mut local = Page {
            columns: vec!["result".into()],
            routine: Some(signature.clone()),
            ..Page::default()
        };
        local.push(vec![Some(parameter.into())]);
        assert!(!local.agent_summary(true).to_string().contains(parameter));
        assert!(signature.call(vec![]).is_err());
        assert!(signature.call(vec![Some("\u{202e}bad".into())]).is_err());
        let operation = signature.call(vec![Some(parameter.into())])?;
        let Operation::CallRoutine(call) = &operation else {
            bail!("Expected a call")
        };
        assert_eq!(
            call.statement()?,
            "SELECT (\"private\".\"test\"\"fn\"($1::pg_catalog.text::pg_catalog.text))::pg_catalog.text AS result"
        );
        assert!(call.preview()?.contains(parameter));
        assert!(call.preview()?.contains("\"luma\" / \"private\""));
        assert!(!format!("{operation:?}").contains(parameter));
        assert_eq!(source.risk(&operation)?, Risk::Write);
        for query in ["CALL test_fn()", "SELECT test_fn('a')"] {
            assert!(source.risk(&Operation::Query(query.into())).is_err());
        }
        for (production, read_only) in [(true, false), (false, true)] {
            let protected = Source {
                production,
                read_only,
                ..source.clone()
            };
            assert!(protected.risk(&operation).is_err());
        }
        assert!(
            Request::prepare(session.clone(), agent(), operation.clone(), audit.clone())
                .await
                .is_err()
        );
        assert!(
            Request::prepare(
                session.clone(),
                agent(),
                Operation::RoutineSignature {
                    name: "choose".into(),
                    kind: "FUNCTION".into()
                },
                audit.clone()
            )
            .await
            .is_err()
        );
        assert!(
            Request::prepare(
                session.renew(Grant::Data),
                Actor::User,
                operation.clone(),
                audit.clone()
            )
            .await
            .is_err()
        );
        let prepare = || {
            Request::prepare(
                session.clone(),
                Actor::User,
                operation.clone(),
                audit.clone(),
            )
        };
        assert!(
            prepare()
                .await?
                .execute_console(Zeroizing::default(), true, SqlConsole::default())
                .await
                .is_err()
        );
        assert!(
            prepare()
                .await?
                .execute(Zeroizing::default(), false)
                .await
                .is_err()
        );
        let revoked = prepare().await?;
        session.close();
        assert!(revoked.execute(Zeroizing::default(), true).await.is_err());
        let log = tokio::fs::read_to_string(&audit).await?;
        assert!(!log.contains(parameter));
        for status in ["declined", "denied", "console-denied", "revoked"] {
            assert!(log.contains(status));
        }
        Ok(())
    }

    pub(crate) async fn exercise(source: &Source, secret: &str) -> Result<()> {
        let root = tempfile::tempdir()?;
        let session = Session::new(source.clone(), Grant::Data);
        let run = |operation, approval| {
            let session = session.clone();
            let audit = root.path().join("audit");
            async move {
                Request::prepare(session, Actor::User, operation, audit)
                    .await?
                    .execute(Zeroizing::new(secret.to_owned()), approval)
                    .await
            }
        };
        let inspect = |name: &str, kind: &str| {
            run(
                Operation::RoutineSignature {
                    name: name.to_owned(),
                    kind: kind.to_owned(),
                },
                false,
            )
        };
        let suffix = source.id.simple();
        let function = format!("echo_{suffix}");
        let procedure = format!("insert_{suffix}");
        let unsupported = format!("out_{suffix}");
        let mixed = format!("mixed_{suffix}");
        let named = format!("named_{suffix}");
        let wide = format!("wide_{suffix}");
        let inputs = (1..=20)
            .map(|index| format!("IN arg{index} INT"))
            .collect::<Vec<_>>()
            .join(", ");
        let table = format!("records_{suffix}");
        let postgres = source.engine == Engine::Postgres;
        let endpoint = crate::transport::open(source).await?;
        run(
            Operation::Query(format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, note TEXT)"
            )),
            true,
        )
        .await?;
        if postgres {
            let mut connection = open_postgres(&endpoint, secret, "Luma test").await?;
            connection.execute(format!("CREATE FUNCTION {function}(note text) RETURNS text LANGUAGE sql AS $$ SELECT note $$").as_str()).await?;
            connection.execute(format!("CREATE PROCEDURE {procedure}(IN k integer, IN message text) LANGUAGE sql AS $$ INSERT INTO {table} VALUES(k, message) $$").as_str()).await?;
            connection.execute(format!("CREATE FUNCTION {unsupported}(OUT message bytea) LANGUAGE sql AS $$ SELECT NULL::bytea $$").as_str()).await?;
            connection.execute(format!("CREATE PROCEDURE {mixed}(IN n integer, OUT note text, INOUT total bigint, OUT exact numeric, OUT unknown_flag boolean)
                LANGUAGE plpgsql AS $$ BEGIN note := 'ok'; total := total + n; exact := 12345678901234567890.12345000; unknown_flag := NULL; END $$").as_str()).await?;
            connection.execute(format!("CREATE PROCEDURE {wide}({inputs}, OUT answer INT) LANGUAGE plpgsql AS $$ BEGIN answer := arg1 + arg20; END $$").as_str()).await?;
        } else {
            let mut connection = open_mysql(&endpoint, secret).await?;
            connection.execute(format!("CREATE FUNCTION {function}(note TEXT) RETURNS TEXT DETERMINISTIC NO SQL RETURN note").as_str()).await?;
            connection.execute(format!("CREATE PROCEDURE {procedure}(IN k INT, IN message TEXT) BEGIN INSERT INTO {table} VALUES(k, message); SELECT k AS inserted, CAST('2026-12-15' AS DATE), CAST('2026-12-15 04:05:06.123456' AS DATETIME(6)), CAST('12:34:56' AS TIME); END").as_str()).await?;
            connection
                .execute(
                    format!("CREATE PROCEDURE {unsupported}(OUT message BLOB) SET message = NULL")
                        .as_str(),
                )
                .await?;
            connection.execute(format!("CREATE PROCEDURE {mixed}(IN n INT, OUT note TEXT, INOUT total BIGINT, OUT exact DECIMAL(32,8), OUT unknown_flag BOOLEAN)
                BEGIN SET note = 'ok', total = total + n, exact = 12345678901234567890.12345000, unknown_flag = NULL; SELECT n AS ordinary; END").as_str()).await?;
            connection.execute(format!("CREATE PROCEDURE {wide}({inputs}, OUT answer INT) SET answer = arg1 + arg20").as_str()).await?;
        }
        assert!(
            inspect(
                &unsupported,
                if postgres { "FUNCTION" } else { "PROCEDURE" }
            )
            .await
            .is_err()
        );
        assert!(inspect(&procedure, "FUNCTION").await.is_err());
        let signature = inspect(&mixed, "PROCEDURE")
            .await
            .context("Inspect mixed procedure")?
            .routine
            .context("Missing mixed signature")?;
        assert_eq!(signature.parameters().len(), 5);
        assert!(signature.call(vec![None; 5]).is_err());
        let operation = signature.call(vec![Some("2".into()), Some("9007199254740993".into())])?;
        let Operation::CallRoutine(call) = &operation else {
            bail!("Expected routine call")
        };
        let preview = call.preview()?;
        assert!(preview.contains("INOUT") && preview.contains("9007199254740993"));
        let result = run(operation, true).await?;
        if postgres {
            assert!(result.rows.is_empty());
        } else {
            assert_eq!(result.rows, [[Some("2".into())]]);
        }
        let output = result.routine_output.context("Missing OUT values")?;
        assert_eq!(output.columns, ["note", "total", "exact", "unknown_flag"]);
        assert_eq!(
            output.rows,
            [[
                Some("ok".into()),
                Some("9007199254740995".into()),
                Some("12345678901234567890.12345000".into()),
                None
            ]]
        );
        assert_eq!(output.agent_summary(true), serde_json::Value::Null);
        let result = run(signature.call(vec![Some("1".into()), None])?, true).await?;
        assert_eq!(
            result
                .routine_output
                .context("Missing nullable result")?
                .rows
                .first()
                .and_then(|row| row.get(1)),
            Some(&None)
        );
        let signature = inspect(&wide, "PROCEDURE")
            .await
            .context("Inspect wide procedure")?
            .routine
            .context("Missing wide signature")?;
        let values = (1..=20).map(|index| Some(index.to_string())).collect();
        let result = run(signature.call(values)?, true).await?;
        assert_eq!(
            result.routine_output.context("Missing wide result")?.rows,
            [[Some("21".into())]]
        );
        if matches!(source.engine, Engine::Postgres | Engine::Mariadb) {
            if postgres {
                let mut connection = open_postgres(&endpoint, secret, "Luma test").await?;
                connection.execute(format!("CREATE FUNCTION {named}(INOUT amount integer, OUT doubled integer) LANGUAGE sql AS $$ SELECT amount + 1, amount * 2 $$").as_str()).await?;
            } else {
                let mut connection = open_mysql(&endpoint, secret).await?;
                connection.execute(format!("CREATE FUNCTION {named}(INOUT amount INT, OUT doubled INT) RETURNS INT DETERMINISTIC NO SQL BEGIN SET doubled=amount*2, amount=amount+1; RETURN 99; END").as_str()).await?;
            }
            let signature = inspect(&named, "FUNCTION")
                .await
                .context("Inspect named function")?
                .routine
                .context("Missing named function")?;
            let result = run(signature.call(vec![Some("14".into())])?, true)
                .await
                .context("Invoke named function")?;
            let output = result
                .routine_output
                .context("Missing named function output")?;
            assert_eq!(output.columns, ["amount", "doubled"]);
            assert_eq!(output.rows, [[Some("15".into()), Some("28".into())]]);
            if postgres {
                assert!(result.rows.is_empty());
                let mut connection = open_postgres(&endpoint, secret, "Luma test").await?;
                connection
                    .execute(format!("DROP FUNCTION {named}(integer)").as_str())
                    .await?;
            } else {
                assert_eq!(result.rows, [[Some("99".into())]]);
                let mut connection = open_mysql(&endpoint, secret).await?;
                connection
                    .execute(format!("DROP FUNCTION {named}").as_str())
                    .await?;
            }
        }
        let signature = inspect(&procedure, "PROCEDURE")
            .await?
            .routine
            .context("Missing procedure")?;
        assert_eq!(signature.parameters().len(), 2);
        let marker = "hello '); DROP TABLE records; -- 🚀";
        let insert = signature.call(vec![Some("42".into()), Some(marker.into())])?;
        let select = Operation::Query(format!("SELECT note FROM {table}"));
        assert!(run(insert.clone(), false).await.is_err());
        assert!(run(select.clone(), false).await?.rows.is_empty());
        let result = run(insert, true).await?;
        if !postgres {
            assert_eq!(
                result.rows,
                [[
                    Some("42".to_owned()),
                    Some("2026-12-15".to_owned()),
                    Some("2026-12-15 04:05:06.123456".to_owned()),
                    Some("12:34:56".to_owned())
                ]]
            );
        }
        assert_eq!(run(select, false).await?.rows, [[Some(marker.to_owned())]]);
        let signature = inspect(&function, "FUNCTION")
            .await?
            .routine
            .context("Missing function")?;
        for value in [None, Some(String::new()), Some(marker.to_owned())] {
            let result = run(signature.call(vec![value.clone()])?, true).await?;
            assert_eq!(result.rows, [[value]]);
            assert_eq!(result.affected, 0);
            assert_eq!(result.agent_summary(true), serde_json::Value::Null);
            assert!(!result.editable);
        }
        let stale = signature.call(vec![Some(marker.to_owned())])?;
        if postgres {
            let mut connection = open_postgres(&endpoint, secret, "Luma test").await?;
            connection.execute(format!("CREATE OR REPLACE FUNCTION {function}(note text) RETURNS text LANGUAGE sql AS $$ SELECT 'changed'::text $$").as_str()).await?;
            assert!(run(stale, true).await.is_err());
            // PostgreSQL permits these distinct input signatures, but both CALL sites
            // have exactly the same typed arguments once OUT placeholders are included.
            let ambiguous = format!("ambiguous_{suffix}");
            connection.execute(format!("CREATE PROCEDURE {ambiguous}(IN n integer, OUT result integer) LANGUAGE plpgsql AS $$ BEGIN result := n; END $$").as_str()).await?;
            let selected = inspect(&ambiguous, "PROCEDURE")
                .await?
                .routine
                .context("Single output")?;
            connection.execute(format!("CREATE PROCEDURE {ambiguous}(IN n integer, IN result integer) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$").as_str()).await?;
            assert!(inspect(&ambiguous, "PROCEDURE").await.is_err());
            assert!(
                run(selected.call(vec![Some("4".into())])?, true)
                    .await
                    .is_err()
            );
            connection.execute(format!("DROP PROCEDURE {ambiguous}(integer); DROP PROCEDURE {ambiguous}(integer, integer)").as_str()).await?;
            connection.execute(format!("CREATE FUNCTION {function}(k integer) RETURNS integer LANGUAGE sql AS $$ SELECT k $$").as_str()).await?;
            let choices = inspect(&function, "FUNCTION").await?;
            assert!(choices.routine.is_none());
            assert_eq!(choices.routine_signatures.len(), 2);
            let mut results = Vec::new();
            for selected in choices.routine_signatures {
                let result = run(selected.call(vec![Some("45".into())])?, true).await?;
                results.push(result.rows);
            }
            assert!(results.contains(&vec![vec![Some("45".to_owned())]]));
            assert!(results.contains(&vec![vec![Some("changed".to_owned())]]));
            connection
                .execute(format!("DROP PROCEDURE {mixed}; DROP PROCEDURE {wide}").as_str())
                .await?;
            connection.execute(format!("DROP FUNCTION {function}(integer); DROP FUNCTION {function}(text); DROP FUNCTION {unsupported}(); DROP PROCEDURE {procedure}(integer,text)").as_str()).await?;
        } else {
            let mut connection = open_mysql(&endpoint, secret).await?;
            connection
                .execute(format!("DROP FUNCTION {function}").as_str())
                .await?;
            connection.execute(format!("CREATE FUNCTION {function}(note TEXT) RETURNS TEXT DETERMINISTIC NO SQL RETURN 'changed'").as_str()).await?;
            assert!(run(stale, true).await.is_err());
            connection
                .execute(format!("DROP FUNCTION {function}").as_str())
                .await?;
            connection
                .execute(format!("DROP PROCEDURE {procedure}").as_str())
                .await?;
            connection.execute(format!("CREATE PROCEDURE {procedure}() BEGIN SELECT 123; SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='later failure'; END").as_str()).await?;
            let signature = inspect(&procedure, "PROCEDURE")
                .await?
                .routine
                .context("Missing procedure")?;
            assert!(run(signature.call(vec![])?, true).await.is_err());
            connection
                .execute(format!("DROP PROCEDURE {procedure}").as_str())
                .await?;
            connection
                .execute(format!("DROP PROCEDURE {unsupported}").as_str())
                .await?;
            connection
                .execute(format!("DROP PROCEDURE {mixed}").as_str())
                .await?;
            connection
                .execute(format!("DROP PROCEDURE {wide}").as_str())
                .await?;
        }
        run(Operation::Query(format!("DROP TABLE {table}")), true).await?;
        let audit = tokio::fs::read_to_string(root.path().join("audit")).await?;
        assert!(audit.contains("routine-rejected"));
        assert!(!audit.contains(marker));
        Ok(())
    }
}
