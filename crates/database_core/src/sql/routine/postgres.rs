use super::{
    MAX_PARAMETERS, Mode, Parameter, Rejected, RoutineCall, RoutineSignature, UNAVAILABLE,
    UNSUPPORTED, database, postgres_cell, results,
};
use crate::{MAX_BYTES, MAX_ROWS, Page, Session};
use anyhow::{Result, bail, ensure};
use sqlx::{
    Column, Encode, Executor, PgConnection, Postgres, Row, Statement, Type, ValueRef,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgRow, PgTypeInfo, PgValueFormat, PgValueRef, types::Oid},
};
use std::sync::Arc;

fn supported(datatype: &str) -> bool {
    matches!(
        datatype,
        "int2"
            | "int4"
            | "int8"
            | "float4"
            | "float8"
            | "numeric"
            | "bool"
            | "text"
            | "varchar"
            | "bpchar"
            | "date"
            | "timestamp"
            | "timestamptz"
            | "time"
            | "uuid"
            | "json"
            | "jsonb"
    )
}

pub(super) async fn signatures(
    connection: &mut PgConnection,
    session: &Session,
    name: &str,
    kind: &str,
) -> Result<Vec<Arc<RoutineSignature>>> {
    // proargtypes identifies the overload but omits OUT. proallargtypes and proargmodes
    // preserve the declaration order needed by CALL and by the output grid.
    let rows = sqlx::query(
        "SELECT pg_catalog.current_database()::text, n.nspname::text,
        p.oid::text || '/' || p.xmin::text, p.pronargdefaults=0 AND p.provariadic=0,
        ARRAY(SELECT pg_catalog.unnest(p.proargtypes)), p.proargnames,
        ARRAY(SELECT mode::text FROM pg_catalog.unnest(p.proargmodes) modes(mode)),
        ARRAY(SELECT CASE WHEN t.typnamespace='pg_catalog'::regnamespace
                          THEN t.oid::text || ':' || t.typname::text END
              FROM pg_catalog.unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[]))
                  WITH ORDINALITY AS argument(type_id, position)
              LEFT JOIN pg_catalog.pg_type t ON t.oid=argument.type_id
              ORDER BY argument.position),
        CASE WHEN r.typnamespace='pg_catalog'::regnamespace THEN r.typname::text END,
        pg_catalog.has_function_privilege(p.oid, 'EXECUTE'),
        p.prokind <> 'p' OR count(*) OVER (
            PARTITION BY pg_catalog.array_to_string(COALESCE(p.proallargtypes,p.proargtypes::oid[]), ',')
        ) = 1
        FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
        JOIN pg_catalog.pg_type r ON r.oid=p.prorettype
        WHERE n.nspname=pg_catalog.current_schema() AND p.proname=$1 AND p.prokind::text=$2
        ORDER BY p.oid LIMIT $3",
    )
    .bind(name)
    .bind(if kind == "FUNCTION" { "f" } else { "p" })
    .bind((MAX_ROWS + 1) as i64)
    .fetch_all(connection)
    .await?;
    ensure!(!rows.is_empty() && rows.len() <= MAX_ROWS, UNAVAILABLE);
    let mut signatures = Vec::new();
    let mut rejected = UNAVAILABLE;
    for row in &rows {
        // CALL resolves against all declared types, even for overloads we cannot execute.
        // Do not offer two different input signatures that would emit identical CALLs.
        if !row.try_get::<bool, _>(9)? || !row.try_get::<bool, _>(10)? {
            continue;
        }
        match parse(row, session, name, kind) {
            Ok(mut signature) => {
                signature.overloaded = rows.len() > 1;
                signatures.push(Arc::new(signature));
            }
            Err(error) if error.downcast_ref::<Rejected>() == Some(&UNSUPPORTED) => {
                rejected = UNSUPPORTED;
            }
            Err(error) => return Err(error),
        }
    }
    ensure!(!signatures.is_empty(), rejected);
    signatures.sort_by_cached_key(|signature| signature.input_signature());
    Ok(signatures)
}

fn parse(row: &PgRow, session: &Session, name: &str, kind: &str) -> Result<RoutineSignature> {
    ensure!(
        row.try_get::<&str, _>(0)? == database(session.source()),
        UNAVAILABLE
    );
    ensure!(row.try_get::<bool, _>(3)?, UNSUPPORTED);
    let mut signature =
        RoutineSignature::new(session, name, kind, row.try_get(1)?, row.try_get(2)?)?;
    let input_types = row.try_get::<Vec<Oid>, _>(4)?;
    let names = row
        .try_get::<Option<Vec<String>>, _>(5)?
        .unwrap_or_default();
    let modes = row.try_get::<Vec<String>, _>(6)?;
    let types = row.try_get::<Vec<Option<String>>, _>(7)?;
    ensure!(types.len() <= MAX_PARAMETERS, UNSUPPORTED);
    ensure!(
        (names.is_empty() || names.len() == types.len())
            && (modes.is_empty() || modes.len() == types.len()),
        UNAVAILABLE
    );
    for (index, datatype) in types.into_iter().enumerate() {
        let (oid, datatype) = datatype
            .as_deref()
            .ok_or(UNSUPPORTED)?
            .split_once(':')
            .ok_or(UNAVAILABLE)?;
        ensure!(supported(datatype), UNSUPPORTED);
        let mode = match modes.get(index).map(String::as_str) {
            None | Some("i") => Mode::In,
            Some("o") => Mode::Out,
            Some("b") => Mode::InOut,
            _ => bail!(UNSUPPORTED),
        };
        let name = names
            .get(index)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("${}", index + 1));
        let mut parameter = Parameter::new(name, datatype.to_owned(), mode)?;
        parameter.oid = Some(Oid(oid.parse()?));
        signature.parameters.push(parameter);
    }
    ensure!(
        signature
            .inputs()
            .filter_map(|parameter| parameter.oid)
            .eq(input_types),
        UNAVAILABLE
    );
    let output = row.try_get::<Option<&str>, _>(8)?.ok_or(UNSUPPORTED)?;
    ensure!(
        output == "void"
            || supported(output)
            || (output == "record"
                && (signature.outputs().count() > 1
                    || kind == "PROCEDURE" && signature.outputs().next().is_some())),
        UNSUPPORTED
    );
    Ok(signature)
}

pub(super) fn statement(signature: &RoutineSignature) -> Result<String> {
    let mut arguments = Vec::new();
    let mut bind = 0;
    for parameter in signature.parameters() {
        let datatype = parameter.datatype();
        ensure!(supported(datatype), UNSUPPORTED);
        if parameter.takes_input() {
            bind += 1;
            arguments.push(format!("${bind}::pg_catalog.text::pg_catalog.{datatype}"));
        } else if signature.kind == "PROCEDURE" {
            arguments.push(format!("NULL::pg_catalog.{datatype}"));
        }
    }
    let expression = format!("{}({})", signature.qualified()?, arguments.join(", "));
    if signature.kind == "PROCEDURE" {
        return Ok(format!("CALL {expression}"));
    }
    if signature.outputs().next().is_none() {
        return Ok(format!("SELECT ({expression})::pg_catalog.text AS result"));
    }
    // Evaluate the function once. Aliases also cover anonymous OUT parameters.
    let columns = signature
        .outputs()
        .enumerate()
        .map(|(index, _)| format!("c{index}"))
        .collect::<Vec<_>>();
    let projection = columns
        .iter()
        .map(|name| format!("r.{name}::pg_catalog.text"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!(
        "SELECT {projection} FROM {expression} AS r({})",
        columns.join(", ")
    ))
}

// PostgreSQL cannot project CALL as a subquery. Pass the verified built-in binary
// values back to the same connection for lossless text formatting, including NUMERIC.
struct Output<'a>(PgValueRef<'a>);

impl Type<Postgres> for Output<'_> {
    fn type_info() -> PgTypeInfo {
        <String as Type<Postgres>>::type_info()
    }
}

impl Encode<'_, Postgres> for Output<'_> {
    fn produces(&self) -> Option<PgTypeInfo> {
        Some(self.0.type_info().into_owned())
    }

    fn encode_by_ref(&self, buffer: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if self.0.is_null() {
            return Ok(IsNull::Yes);
        }
        buffer.extend_from_slice(self.0.as_bytes()?);
        Ok(IsNull::No)
    }
}

async fn procedure_output(
    connection: &mut PgConnection,
    row: &PgRow,
    signature: &RoutineSignature,
) -> Result<Page> {
    let count = signature.outputs().count();
    ensure!(row.len() == count, "Unexpected output columns");
    let columns = (1..=count)
        .map(|index| format!("${index}::pg_catalog.text"))
        .collect::<Vec<_>>()
        .join(", ");
    let statement = format!("SELECT {columns}");
    let mut query = sqlx::query(&statement);
    let mut bytes = 0;
    for (index, parameter) in signature.outputs().enumerate() {
        let value = row.try_get_raw(index)?;
        ensure!(
            value.format() == PgValueFormat::Binary && value.type_info().oid() == parameter.oid,
            "Unexpected output type"
        );
        if !value.is_null() {
            bytes += value.as_bytes().map_err(sqlx::Error::Decode)?.len();
            ensure!(bytes <= MAX_BYTES, "Row exceeds result limit");
        }
        query = query.bind(Output(value));
    }
    results(connection.fetch_many(query), |_| 0, postgres_cell).await
}

pub(super) async fn invoke(
    connection: &mut PgConnection,
    session: &Session,
    call: &RoutineCall,
) -> Result<Page> {
    let signature = &call.signature;
    let statement = call.statement()?;
    let prepared = connection
        .prepare(&statement)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if signature.kind == "PROCEDURE" {
        ensure!(
            prepared
                .columns()
                .iter()
                .map(|column| column.type_info().oid())
                .eq(signature.outputs().map(|parameter| parameter.oid)),
            UNAVAILABLE
        );
    }
    let mut query = prepared.query();
    for value in &call.arguments {
        query = query.bind(value.as_deref());
    }
    call.check_session(session)?;
    let mut page = Page::default();
    let has_output = signature.outputs().next().is_some();
    let mut result = if has_output && signature.kind == "PROCEDURE" {
        let rows = query.fetch_all(&mut *connection).await?;
        let [row] = rows.as_slice() else {
            bail!("Unexpected output rows");
        };
        procedure_output(connection, row, signature).await?
    } else {
        results(connection.fetch_many(query), |_| 0, postgres_cell).await?
    };
    if !has_output {
        return Ok(result);
    }
    result.columns = signature
        .outputs()
        .map(|parameter| parameter.name.clone())
        .collect();
    result.routine = Some(signature.clone());
    page.routine_output = Some(Box::new(result));
    Ok(page)
}
