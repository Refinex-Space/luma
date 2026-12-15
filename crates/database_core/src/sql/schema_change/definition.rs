use super::{ConstraintKind, TableChange, mysql};
use crate::{Engine, Page};
use anyhow::{Context as _, Result, bail, ensure};
use sqlparser::{
    ast::{BinaryOperator, Expr, UnaryOperator, Value},
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
    tokenizer::Token,
};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl ReferenceAction {
    pub fn sql(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }
}

pub enum TableEdit {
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
        value: Option<String>,
    },
    Primary {
        name: String,
        columns: Vec<String>,
    },
    Unique {
        name: String,
        columns: Vec<String>,
    },
    Check {
        name: String,
        expression: String,
    },
    Foreign {
        name: String,
        columns: Vec<String>,
        table: String,
        targets: Vec<String>,
        on_update: ReferenceAction,
        on_delete: ReferenceAction,
    },
    Drop {
        kind: ConstraintKind,
        name: String,
    },
}

pub(super) fn identifier(engine: Engine, name: &str) -> Result<String> {
    ensure!(
        name.trim() == name
            && !name.contains(['\\', ';'])
            && !name
                .chars()
                .any(|ch| matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            && match engine {
                Engine::Postgres => name.len() <= 63,
                Engine::Mysql | Engine::Mariadb => name.chars().count() <= 64,
                Engine::Sqlite => true,
                _ => false,
            },
        "Invalid database object name"
    );
    super::super::quote(engine, name)
}

pub(super) fn entries<'a>(
    page: &'a Page,
    category: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    page.rows.iter().filter_map(move |row| {
        let [Some(kind), Some(name), Some(detail)] = row.as_slice() else {
            return None;
        };
        (kind == category).then_some((name.as_str(), detail.as_str()))
    })
}

impl Page {
    pub fn table_constraints(&self, engine: Engine) -> Vec<(ConstraintKind, String)> {
        if engine == Engine::Sqlite {
            return super::sqlite::constraints(self);
        }
        entries(self, "constraint")
            .filter_map(|(name, detail)| {
                let kind = if detail.starts_with("PRIMARY KEY") {
                    ConstraintKind::Primary
                } else if detail.starts_with("UNIQUE") {
                    ConstraintKind::Unique
                } else if detail.starts_with("FOREIGN KEY") {
                    ConstraintKind::Foreign
                } else if detail.starts_with("CHECK") {
                    ConstraintKind::Check
                } else {
                    return None;
                };
                Some((kind, name.to_owned()))
            })
            .collect()
    }
}

fn column_definition<'a>(page: &'a Page, column: &str) -> Result<&'a str> {
    entries(page, "column")
        .find_map(|(name, detail)| (name == column).then_some(detail))
        .context("Select a column")
}

fn columns_sql(engine: Engine, page: &Page, columns: &[String]) -> Result<String> {
    let mut seen = HashSet::new();
    ensure!(
        (1..=16).contains(&columns.len()),
        "Select 1–16 distinct columns"
    );
    Ok(columns
        .iter()
        .map(|column| {
            column_definition(page, column)?;
            ensure!(seen.insert(column), "Select 1–16 distinct columns");
            identifier(engine, column)
        })
        .collect::<Result<Vec<_>>>()?
        .join(", "))
}

fn unique_key(page: &Page, columns: &[String]) -> bool {
    if page.truncated || page.next.is_some() || columns.is_empty() {
        return false;
    }
    let mut groups = BTreeMap::new();
    let mut invalid = HashSet::new();
    for row in &page.rows {
        if row.first().and_then(Option::as_deref) != Some("unique key") {
            continue;
        }
        let [_, Some(name), detail] = row.as_slice() else {
            return false;
        };
        let Some((position, column)) = detail
            .as_deref()
            .and_then(|value| value.split_once(':'))
            .and_then(|(seq, column)| Some((seq.parse::<usize>().ok()?, column)))
            .filter(|(position, column)| *position > 0 && !column.is_empty())
        else {
            invalid.insert(name);
            continue;
        };
        if groups
            .entry(name)
            .or_insert_with(BTreeMap::new)
            .insert(position, column)
            .is_some()
        {
            invalid.insert(name);
        }
    }
    groups.iter().any(|(name, key)| {
        !invalid.contains(name)
            && key.len() == columns.len()
            && columns
                .iter()
                .enumerate()
                .all(|(index, column)| key.get(&(index + 1)) == Some(&column.as_str()))
    })
}

fn canonical_type(engine: Engine, input: &str) -> Result<String> {
    ensure!(input.len() <= 64, "Invalid column type");
    let input = input
        .trim()
        .to_ascii_uppercase()
        .replace("CHARACTER VARYING", "VARCHAR");
    if matches!(
        input.as_str(),
        "INTEGER" | "BIGINT" | "SMALLINT" | "BOOLEAN" | "REAL" | "TEXT" | "DATE" | "TIMESTAMP"
    ) {
        return Ok(input);
    }
    if input == "INT" {
        return Ok("INTEGER".into());
    }
    if input == "BLOB" && engine != Engine::Postgres {
        return Ok(input);
    }
    if input == "DOUBLE PRECISION" && engine != Engine::Sqlite {
        return Ok(input);
    }
    let (kind, values) = input
        .strip_suffix(')')
        .and_then(|text| text.split_once('('))
        .context("Invalid column type")?;
    let number = |value: &str| value.trim().parse::<u32>().context("Invalid column type");
    match kind.trim() {
        "VARCHAR" | "CHAR" => {
            let length = number(values)?;
            let max = if kind.trim() == "CHAR" { 255 } else { 65535 };
            ensure!((1..=max).contains(&length), "Invalid column type");
            Ok(format!("{}({length})", kind.trim()))
        }
        "DECIMAL" | "NUMERIC" => {
            let (precision, scale) = values.split_once(',').unwrap_or((values, "0"));
            let (precision, scale) = (number(precision)?, number(scale)?);
            ensure!(
                (1..=65).contains(&precision) && scale <= precision && scale <= 30,
                "Invalid column type"
            );
            Ok(format!("DECIMAL({precision},{scale})"))
        }
        _ => bail!("Invalid column type"),
    }
}

fn widening(engine: Engine, previous: &str, next: &str) -> bool {
    let previous = previous
        .split(" NOT NULL")
        .next()
        .unwrap_or_default()
        .split(" PRIMARY KEY")
        .next()
        .unwrap_or_default();
    let previous = previous.to_ascii_uppercase();
    let previous = previous
        .split_whitespace()
        .take_while(|value| !matches!(*value, "UNSIGNED" | "ZEROFILL"))
        .collect::<Vec<_>>()
        .join(" ");
    let previous = if matches!(engine, Engine::Mysql | Engine::Mariadb)
        && ["INT(", "SMALLINT(", "BIGINT("]
            .iter()
            .any(|ty| previous.starts_with(ty))
    {
        previous.split('(').next().unwrap_or_default()
    } else {
        &previous
    };
    let Ok(previous) = canonical_type(engine, previous) else {
        return false;
    };
    if previous == next {
        return false;
    }
    let parameters = |value: &str| {
        value
            .split_once('(')
            .and_then(|(_, values)| values.strip_suffix(')'))
            .and_then(|values| {
                let (precision, scale) = values.split_once(',').unwrap_or((values, "0"));
                Some((precision.parse::<u32>().ok()?, scale.parse::<u32>().ok()?))
            })
    };
    match (previous.as_str(), next) {
        ("SMALLINT", "INTEGER" | "BIGINT")
        | ("INTEGER", "BIGINT")
        | ("REAL", "DOUBLE PRECISION") => true,
        (old, "TEXT") if old.starts_with("VARCHAR(") && engine == Engine::Postgres => true,
        (old, new)
            if ["VARCHAR(", "DECIMAL("]
                .iter()
                .any(|prefix| old.starts_with(prefix) && new.starts_with(prefix)) =>
        {
            match (parameters(old), parameters(new)) {
                (Some((p, s)), Some((precision, scale))) => {
                    scale >= s && precision - scale >= p - s
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn text_literal(value: &str) -> Result<String> {
    ensure!(
        value.len() <= 1024
            && !value.contains('\\')
            && !value.chars().any(|ch| ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "Invalid default value"
    );
    Ok(format!("'{}'", value.replace('\'', "''")))
}

fn default_literal(column: &str, value: &str) -> Result<String> {
    let kind = column
        .split([' ', '('])
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    match kind.as_str() {
        "SMALLINT" | "INTEGER" | "INT" | "BIGINT" | "TINYINT" => Ok(value
            .parse::<i64>()
            .context("Invalid default value")?
            .to_string()),
        "NUMERIC" | "DECIMAL" | "REAL" | "FLOAT" | "DOUBLE" => {
            ensure!(
                value.len() <= 80 && value.parse::<f64>().is_ok_and(f64::is_finite),
                "Invalid default value"
            );
            Ok(value.to_owned())
        }
        "BOOLEAN" | "BOOL" => Ok(value
            .parse::<bool>()
            .context("Invalid default value")?
            .to_string()
            .to_ascii_uppercase()),
        _ => text_literal(value),
    }
}

fn check_expression(engine: Engine, page: &Page, expression: &str) -> Result<String> {
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        _ => bail!("Invalid schema change"),
    };
    ensure!(
        expression.len() <= 512
            && !expression.contains([';', '\\', '\0'])
            && !expression.contains("--")
            && !expression.contains("/*"),
        "Invalid CHECK expression"
    );
    let mut parser = Parser::new(dialect)
        .with_recursion_limit(16)
        .try_with_sql(expression)
        .map_err(|_| anyhow::anyhow!("Invalid CHECK expression"))?;
    let tree = parser
        .parse_expr()
        .map_err(|_| anyhow::anyhow!("Invalid CHECK expression"))?;
    ensure!(
        parser.peek_token().token == Token::EOF,
        "Invalid CHECK expression"
    );
    fn render(
        expression: &Expr,
        engine: Engine,
        page: &Page,
        depth: usize,
    ) -> Result<(String, bool)> {
        ensure!(depth <= 16, "Invalid CHECK expression");
        let nested = |node| render(node, engine, page, depth + 1);
        Ok(match expression {
            Expr::Identifier(name) => {
                column_definition(page, &name.value).context("Invalid CHECK expression")?;
                (identifier(engine, &name.value)?, true)
            }
            Expr::Value(value) => match &value.value {
                Value::Number(value, false) if value.parse::<f64>().is_ok_and(f64::is_finite) => {
                    (value.clone(), false)
                }
                Value::Boolean(value) => (value.to_string().to_ascii_uppercase(), false),
                Value::SingleQuotedString(value) => (text_literal(value)?, false),
                _ => bail!("Invalid CHECK expression"),
            },
            Expr::BinaryOp { left, op, right }
                if matches!(
                    op,
                    BinaryOperator::Eq
                        | BinaryOperator::NotEq
                        | BinaryOperator::Gt
                        | BinaryOperator::GtEq
                        | BinaryOperator::Lt
                        | BinaryOperator::LtEq
                        | BinaryOperator::And
                        | BinaryOperator::Or
                        | BinaryOperator::Plus
                        | BinaryOperator::Minus
                        | BinaryOperator::Multiply
                ) =>
            {
                let (left, l) = nested(left)?;
                let (right, r) = nested(right)?;
                (format!("({left} {op} {right})"), l || r)
            }
            Expr::IsNull(child) | Expr::IsNotNull(child) => {
                let (sql, uses_column) = nested(child)?;
                let op = if matches!(expression, Expr::IsNull(_)) {
                    "IS NULL"
                } else {
                    "IS NOT NULL"
                };
                (format!("({sql} {op})"), uses_column)
            }
            Expr::Nested(child) => nested(child)?,
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => {
                let (sql, uses_column) = nested(expr)?;
                (format!("(- {sql})"), uses_column)
            }
            _ => bail!("Invalid CHECK expression"),
        })
    }
    let (sql, has_column) = render(&tree, engine, page, 0)?;
    ensure!(has_column, "Invalid CHECK expression");
    Ok(sql)
}

pub(super) fn validate(
    engine: Engine,
    page: &Page,
    edit: TableEdit,
    referenced: Option<&Page>,
) -> Result<TableChange> {
    let quote = |name: &str| identifier(engine, name);
    let column = |name: &str| {
        quote(name)?;
        column_definition(page, name)
    };
    let mysql = matches!(engine, Engine::Mysql | Engine::Mariadb);
    let add = |kind: ConstraintKind, name: String, clause: String| -> Result<TableChange> {
        let primary = kind == ConstraintKind::Primary;
        ensure!(
            !page
                .table_constraints(engine)
                .iter()
                .any(|(existing, existing_name)| {
                    primary && *existing == ConstraintKind::Primary
                        || existing_name.eq_ignore_ascii_case(&name)
                }),
            "Constraint already exists"
        );
        let definition = if primary && mysql {
            clause
        } else {
            format!("CONSTRAINT {} {clause}", quote(&name)?)
        };
        Ok(TableChange::AddConstraint {
            kind,
            name,
            definition,
        })
    };
    Ok(match edit {
        TableEdit::Type {
            column: name,
            data_type,
        } => {
            let previous = column(&name)?;
            let data_type = canonical_type(engine, &data_type)?;
            ensure!(
                engine == Engine::Sqlite || widening(engine, previous, &data_type),
                "Only lossless type widening is supported"
            );
            TableChange::Type {
                column: name,
                data_type,
            }
        }
        TableEdit::Nullable {
            column: name,
            nullable,
        } => {
            let current = column(&name)?;
            ensure!(nullable == current.contains(" NOT NULL"), "No changes");
            ensure!(
                !nullable || !current.contains(" PRIMARY KEY"),
                "A primary key cannot be nullable"
            );
            TableChange::Nullable {
                column: name,
                nullable,
            }
        }
        TableEdit::SetDefault {
            column: name,
            value,
        } => {
            let current = column(&name)?;
            let literal = value
                .as_deref()
                .map(|value| default_literal(current, value))
                .transpose()?;
            TableChange::SetDefault {
                column: name,
                literal,
            }
        }
        TableEdit::Primary { name, columns } => {
            let sql = columns_sql(engine, page, &columns)?;
            let name = if mysql { "PRIMARY".to_owned() } else { name };
            add(
                ConstraintKind::Primary,
                name,
                format!("PRIMARY KEY ({sql})"),
            )?
        }
        TableEdit::Unique { name, columns } => {
            let sql = columns_sql(engine, page, &columns)?;
            add(ConstraintKind::Unique, name, format!("UNIQUE ({sql})"))?
        }
        TableEdit::Check { name, expression } => {
            if mysql {
                mysql::check_supported(engine, page)?;
            }
            let sql = check_expression(engine, page, &expression)?;
            add(ConstraintKind::Check, name, format!("CHECK ({sql})"))?
        }
        TableEdit::Foreign {
            name,
            columns,
            table,
            targets,
            on_update,
            on_delete,
        } => {
            let parent = referenced.context("Select a referenced table")?;
            ensure!(
                parent.describes_base_table(engine, &table),
                "Table metadata is incomplete"
            );
            ensure!(
                columns.len() == targets.len() && unique_key(parent, &targets),
                "Reference an ordered primary or unique key"
            );
            let local = columns_sql(engine, page, &columns)?;
            let remote = columns_sql(engine, parent, &targets)?;
            for action in [on_update, on_delete] {
                if action == ReferenceAction::SetNull {
                    for name in &columns {
                        let detail = column(name)?;
                        ensure!(
                            !detail.contains(" NOT NULL") && !detail.contains(" PRIMARY KEY"),
                            "SET NULL requires nullable columns"
                        );
                    }
                }
                ensure!(
                    !mysql || action != ReferenceAction::SetDefault,
                    "SET DEFAULT is not supported by this engine"
                );
            }
            add(
                ConstraintKind::Foreign,
                name,
                format!(
                    "FOREIGN KEY ({local}) REFERENCES {} ({remote}) ON UPDATE {} ON DELETE {}",
                    quote(&table)?,
                    on_update.sql(),
                    on_delete.sql()
                ),
            )?
        }
        TableEdit::Drop { kind, name } => {
            quote(&name)?;
            ensure!(
                page.table_constraints(engine)
                    .contains(&(kind, name.clone())),
                "Select an existing constraint"
            );
            TableChange::DropConstraint { kind, name }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_unique_index_never_proves_a_unique_prefix() {
        for tail in [
            None,
            Some("malformed".to_owned()),
            Some("1:code".into()),
            Some("3:".into()),
        ] {
            let mut page = Page::default();
            page.push(vec![
                Some("unique key".into()),
                Some("partial".into()),
                Some("1:code".into()),
            ]);
            page.push(vec![
                Some("unique key".into()),
                Some("partial".into()),
                tail,
            ]);
            assert!(!unique_key(&page, &["code".into()]));
        }
    }
}
