use super::{
    ConstraintKind, TableChange,
    definition::{entries, identifier},
};
use crate::{Engine, Page};
use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;

const ATTRIBUTES: &str = "Cannot safely preserve this column's attributes";
const UNSUPPORTED: &str = "The server cannot enforce this constraint";

pub(super) fn check_supported(engine: Engine, page: &Page) -> Result<()> {
    let version = entries(page, "version").next().context(UNSUPPORTED)?.1;
    let mut numbers = version.split(['.', '-']).take(3).map(str::parse::<u16>);
    let mut part = || numbers.next().context(UNSUPPORTED)?.context(UNSUPPORTED);
    let version = (part()?, part()?, part()?);
    ensure!(
        if engine == Engine::Mysql {
            version >= (8, 0, 16)
        } else {
            version >= (10, 2, 1)
        },
        UNSUPPORTED
    );
    Ok(())
}

pub(super) async fn guard(connection: &mut sqlx::MySqlConnection, engine: Engine) -> Result<()> {
    let safe:i64=sqlx::query_scalar("SELECT CAST((@@SESSION.foreign_key_checks=1 AND @@SESSION.unique_checks=1
        AND @@SESSION.sql_quote_show_create=1 AND (FIND_IN_SET('STRICT_ALL_TABLES',@@SESSION.sql_mode)>0
        OR FIND_IN_SET('STRICT_TRANS_TABLES',@@SESSION.sql_mode)>0)
        AND FIND_IN_SET('NO_FIELD_OPTIONS',@@SESSION.sql_mode)=0 AND FIND_IN_SET('NO_KEY_OPTIONS',@@SESSION.sql_mode)=0
        AND FIND_IN_SET('NO_TABLE_OPTIONS',@@SESSION.sql_mode)=0) AS SIGNED)")
        .fetch_one(&mut *connection).await?;
    ensure!(safe == 1, UNSUPPORTED);
    if engine == Engine::Mariadb {
        let enforced: i64 =
            sqlx::query_scalar("SELECT CAST(@@SESSION.check_constraint_checks AS SIGNED)")
                .fetch_one(connection)
                .await?;
        ensure!(enforced == 1, UNSUPPORTED);
    }
    Ok(())
}

fn column_clause<'a>(ddl: &'a str, table: &str, quoted: &str) -> Result<&'a str> {
    // A comment or default can contain a newline, comma, or text resembling another column.
    ensure!(
        !ddl.contains(['\\', ';']) && !ddl.contains("/*") && !ddl.contains("--"),
        ATTRIBUTES
    );
    let body = ddl
        .strip_prefix(&format!("CREATE TABLE {table} ("))
        .context(ATTRIBUTES)?;
    let mut quote = None;
    let mut depth = 0usize;
    let mut start = 0;
    let mut found = None;
    for (offset, ch) in body.char_indices() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '`' | '"' => quote = Some(ch),
            '(' => depth += 1,
            ',' | ')' if depth == 0 => {
                let item = body.get(start..offset).context(ATTRIBUTES)?.trim();
                if let Some(rest) = item
                    .strip_prefix(quoted)
                    .and_then(|rest| rest.strip_prefix(' '))
                {
                    ensure!(found.is_none(), ATTRIBUTES);
                    found = Some(rest);
                }
                if ch == ')' {
                    return found.context(ATTRIBUTES);
                }
                start = offset + 1;
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    bail!(ATTRIBUTES)
}

pub(super) fn modify(engine: Engine, page: &Page, change: &TableChange) -> Result<String> {
    let (column, next_type, nullable) = match change {
        TableChange::Type { column, data_type } => (column, Some(data_type.as_str()), None),
        TableChange::Nullable { column, nullable } => (column, None, Some(*nullable)),
        _ => bail!(ATTRIBUTES),
    };
    let column = identifier(engine, column)?;
    let (table, ddl) = entries(page, "ddl").next().context(ATTRIBUTES)?;
    let original = column_clause(ddl, &identifier(engine, table)?, &column)?;
    ensure!(!original.chars().any(char::is_control), ATTRIBUTES);
    let grammar = Regex::new(concat!(
        r"(?i)^(?<ty>(?:tinyint|smallint|mediumint|int|bigint|decimal|float|double|varchar|char|text|longtext|date|datetime|timestamp|time|binary|varbinary|blob)(?:\([0-9]+(?:,[0-9]+)?\))?)",
        r"(?<attributes>(?: unsigned)?(?: zerofill)?(?: character set [a-z0-9_]+)?(?: collate [a-z0-9_]+)?)",
        r"(?<null> not null| null)?",
        r"(?<default> default (?:null|'(?:[^']|'')*'|-?[0-9]+(?:\.[0-9]+)?|current_timestamp(?:\([0-9]*\))?))?",
        r"(?<tail>(?: on update current_timestamp(?:\([0-9]*\))?)?(?: auto_increment)?(?: comment '(?:[^']|'')*')?)$"
    ))?;
    let captures = grammar.captures(original).context(ATTRIBUTES)?;
    let part = |name| {
        captures
            .name(name)
            .map(|value| value.as_str())
            .unwrap_or_default()
    };
    let data_type = next_type.unwrap_or_else(|| part("ty"));
    let attributes = part("attributes");
    let null = match nullable {
        Some(true) => " NULL",
        Some(false) => " NOT NULL",
        None => part("null"),
    };
    let default = part("default");
    let default = if nullable == Some(false) && default.eq_ignore_ascii_case(" DEFAULT NULL") {
        ""
    } else {
        default
    };
    let tail = part("tail");
    ensure!(
        nullable != Some(true) || !tail.to_ascii_lowercase().contains("auto_increment"),
        ATTRIBUTES
    );
    Ok(format!(
        "MODIFY COLUMN {column} {data_type}{attributes}{null}{default}{tail}"
    ))
}

pub(super) fn drop_constraint(engine: Engine, kind: ConstraintKind, name: &str) -> Result<String> {
    let name = identifier(engine, name)?;
    Ok(match kind {
        ConstraintKind::Primary => "DROP PRIMARY KEY".into(),
        ConstraintKind::Unique => format!("DROP INDEX {name}"),
        ConstraintKind::Foreign => format!("DROP FOREIGN KEY {name}"),
        ConstraintKind::Check if engine == Engine::Mysql => format!("DROP CHECK {name}"),
        ConstraintKind::Check => format!("DROP CONSTRAINT {name}"),
    })
}
