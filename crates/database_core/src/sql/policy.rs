use std::ops::ControlFlow;

use anyhow::{Result, anyhow, bail, ensure};
use sqlparser::{
    ast::{
        AlterTableOperation, BinaryOperator, CreateTableOptions, DataType, Expr, ObjectName,
        ObjectType, Query, Select, Statement, TableFactor, Value, ValueWithSpan, Visit, Visitor,
    },
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
    tokenizer::Tokenizer,
};

use crate::{Engine, Risk};

pub(super) fn classify(engine: Engine, sql: &str) -> Result<Risk> {
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        _ => bail!("Not a SQL data source"),
    };
    let sql = sql.trim();
    let sql = sql.strip_suffix(';').unwrap_or(sql);
    // Executable comments and dialect-dependent quoting can change the statement the server sees.
    ensure!(
        sql.len() <= 32 * 1024
            && !sql.contains(['\0', '\\'])
            && !sql.contains("--")
            && !sql.contains("/*")
            && !sql.contains("*/")
            && !(matches!(engine, Engine::Mysql | Engine::Mariadb) && sql.contains(['#', '@'])),
        "Use one SQL statement without comments or escape sequences"
    );
    let tokens = Tokenizer::new(dialect, sql)
        .tokenize()
        .map_err(|_| anyhow!("Invalid SQL tokens"))?;
    ensure!(tokens.len() <= 1024, "SQL statement too complex");
    if sql.contains(';') {
        // Permit delimiters only inside standard string literals. Other quoting
        // modes and server-dependent escapes remain outside this allowlist.
        let quoted = tokens
            .iter()
            .filter_map(|token| match token {
                sqlparser::tokenizer::Token::SingleQuotedString(value) => {
                    Some(value.matches(';').count())
                }
                _ => None,
            })
            .sum::<usize>();
        ensure!(
            quoted == sql.matches(';').count(),
            "Run one statement at a time"
        );
    }
    let statements = Parser::new(dialect)
        .with_recursion_limit(32)
        .with_tokens(tokens)
        .parse_statements()
        .map_err(|_| anyhow!("Invalid or unsupported SQL syntax"))?;
    let [statement] = statements.as_slice() else {
        bail!("Run one statement at a time");
    };
    let risk = match statement {
        Statement::Query(_) => Risk::Read,
        Statement::Explain {
            analyze: false,
            statement,
            options: None,
            ..
        } if matches!(statement.as_ref(), Statement::Query(_)) => Risk::Read,
        Statement::Insert(insert)
            if insert.returning.is_none()
                && insert.output.is_none()
                && !insert.overwrite
                && !insert.replace_into
                && insert.or.is_none()
                && insert.on.is_none() =>
        {
            Risk::Write
        }
        Statement::Update(update)
            if update.selection.is_some()
                && update.returning.is_none()
                && update.output.is_none()
                && update.from.is_none()
                && update.table.joins.is_empty() =>
        {
            Risk::Write
        }
        Statement::Delete(delete)
            if delete.selection.is_some()
                && delete.returning.is_none()
                && delete.output.is_none()
                && delete.using.is_none()
                && delete.tables.is_empty() =>
        {
            Risk::Write
        }
        Statement::CreateTable(table)
            if !table.external
                && !table.or_replace
                && !table.temporary
                && !table.columns.is_empty()
                && table.query.is_none()
                && table.location.is_none()
                && table.with_connection.is_none()
                && matches!(table.table_options, CreateTableOptions::None) =>
        {
            Risk::Schema
        }
        Statement::CreateIndex(_) => Risk::Schema,
        Statement::AlterTable(table)
            if table.table_type.is_none()
                && table.location.is_none()
                && matches!(
                    table.operations.as_slice(),
                    [AlterTableOperation::AddColumn { .. }
                        | AlterTableOperation::RenameColumn { .. }
                        | AlterTableOperation::DropColumn { .. }
                        | AlterTableOperation::AddConstraint { .. }
                        | AlterTableOperation::RenameTable { .. }]
                ) =>
        {
            Risk::Schema
        }
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::Index | ObjectType::View,
            cascade: false,
            purge: false,
            names,
            ..
        } if names.len() == 1 => Risk::Schema,
        _ => bail!("Unsupported operation. Use WHERE for UPDATE and DELETE"),
    };
    if statement.visit(&mut Guard { root: true }).is_break() {
        bail!("Unsafe or unsupported SQL expression");
    }
    Ok(risk)
}

struct Guard {
    root: bool,
}

fn allowed(condition: bool) -> ControlFlow<()> {
    if condition {
        ControlFlow::Continue(())
    } else {
        ControlFlow::Break(())
    }
}

impl Visitor for Guard {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        // A SELECT can contain a data-changing CTE, including inside a subquery.
        let root = std::mem::take(&mut self.root);
        allowed(root || matches!(statement, Statement::Query(_)))
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        allowed(
            query.locks.is_empty()
                && query.for_clause.is_none()
                && query.settings.is_none()
                && query.format_clause.is_none()
                && query.pipe_operators.is_empty(),
        )
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        allowed(
            select.into.is_none()
                && select.select_modifiers.is_none()
                && select.optimizer_hints.is_empty(),
        )
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        allowed(match factor {
            TableFactor::Table {
                args: None,
                with_hints,
                sample: None,
                ..
            } => with_hints.is_empty(),
            TableFactor::Derived { sample: None, .. } | TableFactor::NestedJoin { .. } => true,
            _ => false,
        })
    }

    fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<()> {
        allowed(name.0.len() == 1)
    }

    fn pre_visit_value(&mut self, value: &ValueWithSpan) -> ControlFlow<()> {
        allowed(matches!(
            value.value,
            Value::Number(..)
                | Value::Null
                | Value::Boolean(_)
                | Value::SingleQuotedString(_)
                | Value::DoubleQuotedString(_)
                | Value::HexStringLiteral(_)
        ))
    }

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<()> {
        allowed(match expression {
            Expr::Function(function) => matches!(
                function.name.to_string().to_ascii_lowercase().as_str(),
                "count"
                    | "sum"
                    | "avg"
                    | "min"
                    | "max"
                    | "lower"
                    | "upper"
                    | "length"
                    | "char_length"
                    | "abs"
                    | "round"
                    | "coalesce"
                    | "nullif"
                    | "ifnull"
                    | "substr"
                    | "substring"
                    | "trim"
                    | "concat"
                    | "replace"
                    | "date"
                    | "time"
                    | "datetime"
                    | "current_date"
                    | "current_timestamp"
                    | "now"
                    | "version"
                    | "sqlite_version"
                    | "row_number"
                    | "rank"
                    | "dense_rank"
            ),
            Expr::BinaryOp { op, .. } => matches!(
                op,
                BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide
                    | BinaryOperator::Modulo
                    | BinaryOperator::StringConcat
                    | BinaryOperator::Gt
                    | BinaryOperator::Lt
                    | BinaryOperator::GtEq
                    | BinaryOperator::LtEq
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Arrow
                    | BinaryOperator::LongArrow
            ),
            Expr::Cast { data_type, .. }
            | Expr::TypedString(sqlparser::ast::TypedString { data_type, .. }) => matches!(
                data_type,
                DataType::Text
                    | DataType::Varchar(_)
                    | DataType::Char(_)
                    | DataType::Int(_)
                    | DataType::Integer(_)
                    | DataType::BigInt(_)
                    | DataType::Numeric(_)
                    | DataType::Decimal(_)
                    | DataType::Real
                    | DataType::Float(_)
                    | DataType::Date
                    | DataType::Time(..)
                    | DataType::Timestamp(..)
                    | DataType::Datetime(_)
                    | DataType::JSON
                    | DataType::JSONB
                    | DataType::Boolean
                    | DataType::Uuid
            ),
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Value(_)
            | Expr::Nested(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotTrue(_)
            | Expr::IsNotFalse(_)
            | Expr::UnaryOp { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::ILike { .. }
            | Expr::In { .. }
            | Expr::Case { .. }
            | Expr::Exists { .. }
            | Expr::Subquery(_)
            | Expr::Tuple(_)
            | Expr::Substring { .. }
            | Expr::Trim { .. }
            | Expr::Wildcard(_)
            | Expr::QualifiedWildcard(..) => true,
            _ => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialects_allow_single_queries_and_classify_writes() -> Result<()> {
        for engine in [
            Engine::Sqlite,
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Postgres,
        ] {
            for (statement, risk) in [
                ("SELECT 1;", Risk::Read),
                ("SELECT '中文; second part';", Risk::Read),
                ("SELECT 'it''s;still one'", Risk::Read),
                ("SELECT count(*) FROM books WHERE id IN (1,2)", Risk::Read),
                ("WITH c AS (SELECT 1 AS x) SELECT * FROM c", Risk::Read),
                ("EXPLAIN SELECT * FROM books WHERE id = 7", Risk::Read),
                (
                    "INSERT INTO books(id, title) VALUES (1, 'Jane''s book')",
                    Risk::Write,
                ),
                ("UPDATE books SET title = 'New' WHERE id = 1", Risk::Write),
                ("DELETE FROM books WHERE id = 1", Risk::Write),
                (
                    "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT)",
                    Risk::Schema,
                ),
                ("CREATE INDEX books_title ON books(title)", Risk::Schema),
                ("ALTER TABLE books ADD COLUMN price INTEGER", Risk::Schema),
                ("DROP TABLE books", Risk::Schema),
            ] {
                assert_eq!(classify(engine, statement)?, risk, "{engine:?} {statement}");
            }
        }
        Ok(())
    }

    #[test]
    fn bounds_expression_complexity() {
        let nested = format!("SELECT {}1{}", "(".repeat(80), ")".repeat(80));
        assert!(classify(Engine::Sqlite, &nested).is_err());
        let wide = format!("SELECT {}1", "1+".repeat(2000));
        assert!(classify(Engine::Postgres, &wide).is_err());
    }

    #[test]
    fn rejects_nested_writes_functions_files_locks_and_ambiguous_statements() {
        for engine in [
            Engine::Sqlite,
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Postgres,
        ] {
            for statement in [
                "SELECT 1; DELETE FROM books WHERE id = 1",
                "SELECT 'first;'; DELETE FROM books WHERE id = 1",
                "SELECT 1;;",
                "SELECT 'first;'; -- trailing",
                "SELECT 1 /* comment */",
                "SELECT 1 /*! INTO OUTFILE '/tmp/file' */",
                "SELECT * INTO copy FROM books",
                "SELECT * FROM books FOR UPDATE",
                "WITH c AS (DELETE FROM books RETURNING *) SELECT * FROM c",
                "SELECT * FROM (SELECT pg_sleep(3)) AS nested",
                "SELECT * FROM pg_ls_dir('/')",
                "SELECT 1 UNION SELECT load_file('/etc/passwd')",
                "SELECT pg_catalog.pg_advisory_lock(1)",
                "SELECT nextval('sequence')",
                "EXPLAIN ANALYZE SELECT 1",
                "EXPLAIN (ANALYZE true) SELECT 1",
                "EXPLAIN DELETE FROM books WHERE id = 1",
                "SELECT load_extension('lib')",
                "CALL dangerous()",
                "UPDATE books SET title = 'new'",
                "DELETE FROM books",
                "DROP DATABASE app",
                "ATTACH DATABASE 'test' AS other",
                "SELECT * FROM other.books",
                "SELECT 1 INTO OUTFILE 'out'",
                "PRAGMA writable_schema = 1",
                "SET TRANSACTION READ WRITE",
                "BEGIN",
            ] {
                assert!(
                    classify(engine, statement).is_err(),
                    "{engine:?} {statement}"
                );
            }
        }
    }
}
