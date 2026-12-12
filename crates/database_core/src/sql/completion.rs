mod semantic;
pub use semantic::{
    SqlObject, SqlOccurrence, SqlProblem, SqlSymbols, check_sql_symbols, sql_symbols,
};

use std::ops::Range;

use sqlparser::{
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    keywords::Keyword,
    tokenizer::{Location, Token, Tokenizer, Whitespace},
};

use crate::{Engine, MAX_CELL};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlCompletionPosition {
    Statement,
    Table,
    Column,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlRelation {
    pub table: String,
    pub alias: Option<String>,
    pub columns: Vec<String>,
    pub derived: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlCompletionContext {
    pub position: SqlCompletionPosition,
    pub replace: Range<usize>,
    pub prefix: String,
    pub qualifier: Option<String>,
    pub relations: Vec<SqlRelation>,
    pub keywords: Vec<&'static str>,
    pub functions: Vec<&'static str>,
}

struct Item {
    token: Token,
    range: Range<usize>,
    children: Vec<Item>,
}

impl Item {
    fn keyword(&self) -> Keyword {
        match &self.token {
            Token::Word(word) => word.keyword,
            _ => Keyword::NoKeyword,
        }
    }

    fn name(&self) -> Option<&str> {
        if let Token::Word(word) = &self.token {
            Some(&word.value)
        } else {
            None
        }
    }

    fn is_query(&self) -> bool {
        self.children.first().is_some_and(|item| {
            matches!(
                item.keyword(),
                Keyword::SELECT
                    | Keyword::WITH
                    | Keyword::UPDATE
                    | Keyword::INSERT
                    | Keyword::DELETE
            )
        })
    }

    fn alias(&self) -> Option<&str> {
        use Keyword::*;
        match self.keyword() {
            JOIN | LEFT | RIGHT | FULL | INNER | CROSS | NATURAL | OUTER | STRAIGHT_JOIN | ON
            | USING | FROM | INTO | WHERE | HAVING | GROUP | ORDER | LIMIT | OFFSET | UNION
            | EXCEPT | INTERSECT | RETURNING | SET | VALUES | AS | SELECT | WITH | FOR | FETCH
            | WINDOW | QUALIFY | INDEX | USE | FORCE | IGNORE | AND | OR => None,
            _ => self.name(),
        }
    }
}

struct Cursor {
    replace: Range<usize>,
    prefix: String,
    qualifier: Option<String>,
}

fn dialect(engine: Engine) -> Option<&'static dyn Dialect> {
    match engine {
        Engine::Sqlite => Some(&SQLiteDialect {}),
        Engine::Postgres => Some(&PostgreSqlDialect {}),
        Engine::Mysql | Engine::Mariadb => Some(&MySqlDialect {}),
        _ => None,
    }
}

fn fragment(text: &str, quote: Option<char>) -> String {
    let Some(open) = quote else {
        return text.to_owned();
    };
    let close = if open == '[' { ']' } else { open };
    let body = text.strip_prefix(open).unwrap_or(text);
    body.strip_suffix(close)
        .unwrap_or(body)
        .replace(&format!("{close}{close}"), &close.to_string())
}

fn statement(engine: Engine, sql: &str, offset: usize) -> Option<(Vec<Item>, Cursor)> {
    if sql.len() > MAX_CELL || !sql.is_char_boundary(offset) || sql.contains("/*!") {
        return None;
    }
    let dialect = dialect(engine)?;
    let mut raw = Vec::new();
    let incomplete = Tokenizer::new(dialect, sql)
        .tokenize_with_location_into_buf(&mut raw)
        .is_err();
    if raw.len() > 2048 {
        return None;
    }
    let mut positions = Vec::with_capacity(sql.len() + 1);
    let mut location = Location::new(1, 1);
    for (byte, ch) in sql.char_indices() {
        positions.push((location, byte));
        if ch == '\n' {
            location.line += 1;
            location.column = 1;
        } else {
            location.column += 1;
        }
    }
    positions.push((location, sql.len()));
    let byte = |location: Location| {
        positions
            .binary_search_by_key(&location, |(position, _)| *position)
            .ok()
            .and_then(|index| positions.get(index))
            .map(|(_, byte)| *byte)
    };
    let mut cursor = Cursor {
        replace: offset..offset,
        prefix: String::new(),
        qualifier: None,
    };
    if incomplete {
        let end = raw.last().and_then(|item| byte(item.span.end)).unwrap_or(0);
        if offset > end {
            let partial = sql.get(end..offset)?;
            let open = partial.chars().next()?;
            if !dialect.is_delimited_identifier_start(open) {
                return None;
            }
            cursor.prefix = fragment(partial, Some(open));
            cursor.replace = end..offset;
        }
    }

    let mut tokens = Vec::new();
    for entry in raw {
        let range = byte(entry.span.start)?..byte(entry.span.end)?;
        let inside = range.start < offset && offset < range.end;
        let at_end = range.end == offset;
        let mut token = entry.token;
        match &mut token {
            Token::SemiColon if range.start >= offset => break,
            Token::SemiColon => {
                tokens.clear();
                continue;
            }
            Token::Whitespace(Whitespace::SingleLineComment { .. })
                if inside || at_end && !sql.get(range.start..range.end)?.ends_with('\n') =>
            {
                return None;
            }
            Token::Whitespace(Whitespace::MultiLineComment(_)) if inside => return None,
            Token::Whitespace(_) => continue,
            Token::Word(word) => {
                if inside || at_end {
                    cursor.prefix = fragment(sql.get(range.start..offset)?, word.quote_style);
                    cursor.replace = range.clone();
                }
                if engine == Engine::Postgres && word.quote_style.is_none() {
                    word.value.make_ascii_lowercase();
                }
            }
            Token::CopyData { .. } => return None,
            Token::Number(..) if at_end => return None,
            _ if inside => return None,
            _ => {}
        }
        tokens.push(Item {
            token,
            range,
            children: Vec::new(),
        });
    }
    let mut preceding = tokens
        .iter()
        .rev()
        .filter(|item| item.range.end <= cursor.replace.start);
    if preceding
        .next()
        .is_some_and(|item| item.token == Token::Period)
    {
        cursor.qualifier = Some(preceding.next()?.name()?.to_owned());
    }

    // A partial statement frequently has no AST. Keep balanced groups, including
    // an open group at the caret, so nested FROM clauses cannot leak into siblings.
    let mut stack = Vec::new();
    let mut items = Vec::new();
    for item in tokens {
        match item.token {
            Token::LParen => {
                if stack.len() == 32 {
                    return None;
                }
                stack.push((std::mem::take(&mut items), item));
            }
            Token::RParen => {
                if let Some((mut parent, mut group)) = stack.pop() {
                    group.range.end = item.range.start;
                    group.children = items;
                    parent.push(group);
                    items = parent;
                }
            }
            _ => items.push(item),
        }
    }
    while let Some((mut parent, mut group)) = stack.pop() {
        group.range.end = sql.len();
        group.children = items;
        parent.push(group);
        items = parent;
    }
    Some((items, cursor))
}

fn projected_columns(items: &[Item]) -> Vec<String> {
    let Some(select) = items
        .iter()
        .position(|item| item.keyword() == Keyword::SELECT)
    else {
        return vec![];
    };
    let projection = items.get(select + 1..).unwrap_or_default();
    let end = projection
        .iter()
        .position(|item| {
            matches!(
                item.keyword(),
                Keyword::FROM | Keyword::UNION | Keyword::WHERE
            )
        })
        .unwrap_or(projection.len());
    projection
        .get(..end)
        .unwrap_or_default()
        .split(|item| item.token == Token::Comma)
        .filter_map(|field| {
            let last = field.last()?;
            let previous = field.iter().rev().nth(1);
            if previous.is_some_and(|prev| {
                !matches!(
                    prev.token,
                    Token::Period
                        | Token::Word(_)
                        | Token::LParen
                        | Token::Number(..)
                        | Token::SingleQuotedString(_)
                )
            }) {
                return None;
            }
            last.name().map(str::to_owned)
        })
        .collect()
}

fn ctes(items: &[Item], offset: usize, visible: &mut Vec<SqlRelation>) -> usize {
    if items.first().map(Item::keyword) != Some(Keyword::WITH) {
        return 0;
    }
    let mut index = 1 + usize::from(items.get(1).map(Item::keyword) == Some(Keyword::RECURSIVE));
    while let Some(name) = items.get(index).and_then(Item::name) {
        index += 1;
        let explicit = items.get(index).filter(|item| item.token == Token::LParen);
        if explicit.is_some() {
            index += 1;
        }
        if items.get(index).map(Item::keyword) != Some(Keyword::AS) {
            break;
        }
        index += 1;
        while items
            .get(index)
            .is_some_and(|item| matches!(item.keyword(), Keyword::MATERIALIZED | Keyword::NOT))
        {
            index += 1;
        }
        let Some(body) = items.get(index).filter(|item| item.token == Token::LParen) else {
            break;
        };
        if offset <= body.range.end {
            break;
        }
        let columns = if let Some(names) = explicit {
            names
                .children
                .iter()
                .filter_map(Item::name)
                .map(str::to_owned)
                .collect()
        } else {
            projected_columns(&body.children)
        };
        visible.retain(|relation| relation.table != name);
        visible.push(SqlRelation {
            table: name.to_owned(),
            alias: None,
            columns,
            derived: true,
        });
        index += 1;
        if !items
            .get(index)
            .is_some_and(|item| item.token == Token::Comma)
        {
            break;
        }
        index += 1;
    }
    index
}

fn same_name(engine: Engine, left: &str, right: &str) -> bool {
    // Unquoted PostgreSQL words have already been folded. Quoted names retain case.
    if engine == Engine::Postgres {
        left == right
    } else {
        left.eq_ignore_ascii_case(right)
    }
}

fn relation(engine: Engine, items: &[Item], ctes: &[SqlRelation]) -> Option<SqlRelation> {
    let first = items.first()?;
    let mut index = 1;
    let mut table = first.name();
    while items
        .get(index)
        .is_some_and(|item| item.token == Token::Period)
    {
        table = Some(items.get(index + 1)?.name()?);
        index += 2;
    }
    if items.get(index).map(Item::keyword) == Some(Keyword::AS) {
        index += 1;
    }
    let alias = items.get(index).and_then(Item::alias).map(str::to_owned);
    if first.is_query() {
        return Some(SqlRelation {
            table: alias.clone()?,
            alias,
            columns: projected_columns(&first.children),
            derived: true,
        });
    }
    let table = table?;
    if let Some(cte) = ctes.iter().find(|cte| same_name(engine, &cte.table, table)) {
        return Some(SqlRelation {
            alias,
            ..cte.clone()
        });
    }
    Some(SqlRelation {
        table: table.to_owned(),
        alias,
        columns: vec![],
        derived: false,
    })
}

fn source_start(item: &Item, from_list: &mut bool) -> bool {
    use Keyword::*;
    match item.keyword() {
        FROM => {
            *from_list = true;
            true
        }
        JOIN | STRAIGHT_JOIN | UPDATE | INTO => true,
        WHERE | GROUP | ORDER | HAVING | LIMIT | OFFSET | SET | VALUES | RETURNING | ON | USING => {
            *from_list = false;
            false
        }
        _ => *from_list && item.token == Token::Comma,
    }
}

fn active_branch(items: &[Item], offset: usize) -> &[Item] {
    let mut start = 0;
    for (index, item) in items.iter().enumerate() {
        if matches!(
            item.keyword(),
            Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT
        ) {
            if item.range.start >= offset {
                return items.get(start..index).unwrap_or_default();
            }
            start = index + 1;
        }
    }
    items.get(start..).unwrap_or_default()
}

fn containing_query(items: &[Item], offset: usize) -> Option<&Item> {
    let group = items.iter().find(|item| {
        item.token == Token::LParen && item.range.start < offset && offset <= item.range.end
    })?;
    if group.is_query() {
        Some(group)
    } else {
        containing_query(&group.children, offset)
    }
}

fn scope<'a>(
    engine: Engine,
    items: &'a [Item],
    offset: usize,
    visible: &mut Vec<SqlRelation>,
    relations: &mut Vec<SqlRelation>,
) -> &'a [Item] {
    let body = ctes(items, offset, visible);
    let branch = active_branch(items.get(body..).unwrap_or_default(), offset);
    let nested = containing_query(branch, offset);
    if let Some(group) = nested {
        // A CTE or derived table is not visible inside its own definition.
        // An expression subquery may still correlate with its outer query.
        let mut from_list = false;
        let isolated = branch.first().is_some_and(|item| item.range == group.range)
            || branch.windows(2).any(|pair| {
                let [previous, item] = pair else { return false };
                source_start(previous, &mut from_list) && item.range == group.range
            });
        if isolated {
            return scope(engine, &group.children, offset, visible, relations);
        }
    }
    let mut from_list = false;
    for (index, item) in branch.iter().enumerate() {
        if source_start(item, &mut from_list)
            && let Some(rest) = branch.get(index + 1..)
            && let Some(source) = relation(engine, rest, visible)
        {
            let name = source.alias.as_ref().unwrap_or(&source.table);
            relations.retain(|existing| {
                !same_name(
                    engine,
                    existing.alias.as_ref().unwrap_or(&existing.table),
                    name,
                )
            });
            relations.push(source);
        }
    }
    if let Some(group) = nested {
        scope(engine, &group.children, offset, visible, relations)
    } else {
        branch
    }
}

fn position(items: &[Item], cursor: &Cursor) -> SqlCompletionPosition {
    use SqlCompletionPosition::*;
    let mut position = Statement;
    let mut from_list = false;
    for item in items
        .iter()
        .take_while(|item| item.range.start < cursor.replace.start)
    {
        if source_start(item, &mut from_list) || item.keyword() == Keyword::TABLE {
            position = Table;
        } else if item.token == Token::Period && position == Table {
            continue;
        } else if matches!(
            item.keyword(),
            Keyword::SELECT
                | Keyword::ON
                | Keyword::WHERE
                | Keyword::HAVING
                | Keyword::BY
                | Keyword::SET
                | Keyword::RETURNING
                | Keyword::USING
        ) || item.token == Token::LParen
        {
            position = Column;
        } else if position == Table {
            position = if cursor.qualifier.is_some() {
                Table
            } else {
                Statement
            };
        }
    }
    if cursor.qualifier.is_some() && position != Table {
        Column
    } else {
        position
    }
}

fn vocabulary(
    engine: Engine,
    position: SqlCompletionPosition,
    qualified: bool,
) -> (Vec<&'static str>, Vec<&'static str>) {
    use SqlCompletionPosition::*;
    if qualified || position == Table {
        return (vec![], vec![]);
    }
    let mut keywords = vec![
        "SELECT",
        "FROM",
        "WHERE",
        "JOIN",
        "LEFT JOIN",
        "INNER JOIN",
        "ON",
        "AS",
        "GROUP BY",
        "ORDER BY",
        "HAVING",
        "LIMIT",
        "OFFSET",
        "UNION ALL",
        "WITH",
    ];
    if position == Statement {
        keywords.extend([
            "EXPLAIN",
            "INSERT INTO",
            "UPDATE",
            "DELETE FROM",
            "CREATE TABLE",
            "ALTER TABLE",
            "CREATE INDEX",
            "DROP TABLE",
            "SET",
            "VALUES",
        ]);
        if engine == Engine::Sqlite {
            keywords.push("EXPLAIN QUERY PLAN");
        }
        return (keywords, vec![]);
    }
    keywords.extend([
        "AND",
        "OR",
        "NOT",
        "IS NULL",
        "IS NOT NULL",
        "IN",
        "EXISTS",
        "LIKE",
        "BETWEEN",
        "CASE",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "ASC",
        "DESC",
        "DISTINCT",
        "NULL",
        "TRUE",
        "FALSE",
        "CURRENT_DATE",
        "CURRENT_TIMESTAMP",
    ]);
    let mut functions = vec![
        "COUNT", "SUM", "AVG", "MIN", "MAX", "LOWER", "UPPER", "LENGTH", "ABS", "ROUND",
        "COALESCE", "NULLIF", "SUBSTR", "TRIM", "REPLACE",
    ];
    match engine {
        Engine::Sqlite => {
            functions.extend(["SQLITE_VERSION", "DATETIME", "DATE", "TIME", "IFNULL"])
        }
        Engine::Mysql | Engine::Mariadb => functions.extend([
            "VERSION",
            "NOW",
            "CONCAT",
            "DATE",
            "TIME",
            "IFNULL",
            "SUBSTRING",
            "CHAR_LENGTH",
        ]),
        Engine::Postgres => {
            keywords.push("ILIKE");
            functions.extend(["VERSION", "NOW", "CONCAT", "SUBSTRING", "CHAR_LENGTH"]);
        }
        _ => {}
    }
    (keywords, functions)
}

pub fn sql_completion_context(
    engine: Engine,
    sql: &str,
    byte_offset: usize,
) -> Option<SqlCompletionContext> {
    let (items, cursor) = statement(engine, sql, byte_offset)?;
    let mut visible = Vec::new();
    let mut relations = Vec::new();
    let branch = scope(
        engine,
        &items,
        cursor.replace.start,
        &mut visible,
        &mut relations,
    );
    let position = position(branch, &cursor);
    if position == SqlCompletionPosition::Table {
        relations = visible;
    } else if let Some(qualifier) = &cursor.qualifier {
        relations.retain(|relation| {
            same_name(
                engine,
                relation.alias.as_ref().unwrap_or(&relation.table),
                qualifier,
            )
        });
    }
    let (keywords, functions) = vocabulary(engine, position, cursor.qualifier.is_some());
    Some(SqlCompletionContext {
        position,
        replace: cursor.replace,
        prefix: cursor.prefix,
        qualifier: cursor.qualifier,
        relations,
        keywords,
        functions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use SqlCompletionPosition::*;
    use anyhow::{Context, Result};

    fn at(engine: Engine, marked: &str) -> Result<SqlCompletionContext> {
        let offset = marked.find('|').context("Missing caret")?;
        sql_completion_context(engine, &marked.replacen('|', "", 1), offset)
            .context("Expected completions")
    }

    fn tables(context: &SqlCompletionContext) -> Vec<&str> {
        context
            .relations
            .iter()
            .map(|source| source.table.as_str())
            .collect()
    }

    #[test]
    fn finds_tables_before_and_after_the_caret() -> Result<()> {
        for (marked, expected) in [
            (
                "SELECT u.| FROM users AS u JOIN orders o ON o.author = u.id",
                "users",
            ),
            (
                "SELECT * FROM users u JOIN orders o ON o.it| = u.id",
                "orders",
            ),
            ("SELECT * FROM users AS u WHERE u.n|", "users"),
            ("SELECT * FROM users AS u ORDER BY u.n|", "users"),
            ("SELECT lower(p.na|) FROM people p", "people"),
            (
                "SELECT row_number() OVER (ORDER BY t.|) FROM tasks t",
                "tasks",
            ),
            ("INSERT INTO books (ti|) VALUES (1)", "books"),
            ("UPDATE books b SET b.ti| = 1", "books"),
            ("DELETE FROM books WHERE id=|", "books"),
            ("SELECT p.| FROM app.people p", "people"),
            ("SELECT * FROM accounts a, books b WHERE b.i|", "books"),
        ] {
            let result = at(Engine::Postgres, marked)?;
            assert_eq!(result.position, Column, "{marked}");
            assert_eq!(tables(&result), [expected], "{marked}");
        }
        let unqualified = at(
            Engine::Postgres,
            "SELECT | FROM users u JOIN teams t ON t.id=u.team",
        )?;
        assert_eq!(tables(&unqualified), ["users", "teams"]);
        let unknown = at(Engine::Postgres, "SELECT missing.| FROM users u")?;
        assert!(unknown.relations.is_empty());
        assert!(unknown.functions.is_empty() && unknown.keywords.is_empty());
        Ok(())
    }

    #[test]
    fn table_and_statement_positions_do_not_suggest_columns() -> Result<()> {
        for marked in [
            "SELECT * FROM |",
            "SELECT * FROM user u JOIN pr|",
            "SELECT * FROM users, fo|",
            "INSERT INTO |",
            "UPDATE |",
            "DELETE FROM |",
            "ALTER TABLE |",
            "FROM pg_catalog.ta|",
        ] {
            let result = at(Engine::Mysql, marked)?;
            assert_eq!(result.position, Table, "{marked}");
            assert!(result.functions.is_empty());
        }
        assert_eq!(at(Engine::Sqlite, "sel|")?.position, Statement);
        assert_eq!(
            at(Engine::Sqlite, "SELECT * FROM users wh|")?.position,
            Statement
        );
        Ok(())
    }

    #[test]
    fn byte_ranges_replace_only_the_current_word_and_preserve_qualifiers() -> Result<()> {
        for (engine, marked, word, prefix) in [
            (
                Engine::Mysql,
                "SELECT u.`用户|姓名` FROM `账户` AS u",
                "`用户姓名`",
                "用户",
            ),
            (
                Engine::Postgres,
                "SELECT '🌍', u.na|me FROM \"账户\" u",
                "name",
                "na",
            ),
            (
                Engine::Sqlite,
                "SELECT u.\"用户|\" FROM \"账户\" u",
                "\"用户\"",
                "用户",
            ),
        ] {
            let context = at(engine, marked)?;
            assert_eq!(context.qualifier.as_deref(), Some("u"));
            assert_eq!(context.prefix, prefix);
            assert_eq!(tables(&context), ["账户"]);
            assert_eq!(marked.replace('|', "").get(context.replace), Some(word));
        }
        let partial = at(Engine::Mysql, "SELECT * FROM `city|")?;
        assert_eq!(partial.prefix, "city");
        assert_eq!(partial.position, Table);
        assert!(sql_completion_context(Engine::Sqlite, "用户", 1).is_none());
        Ok(())
    }

    #[test]
    fn nested_queries_shadow_names_and_keep_cte_projections() -> Result<()> {
        let inner = at(
            Engine::Postgres,
            "SELECT * FROM outside o WHERE EXISTS (SELECT o.| FROM inside o)",
        )?;
        assert_eq!(tables(&inner), ["inside"]);
        let outer = at(
            Engine::Postgres,
            "SELECT o.| FROM outside o WHERE EXISTS (SELECT 1 FROM inside o)",
        )?;
        assert_eq!(tables(&outer), ["outside"]);
        let cte = at(
            Engine::Postgres,
            "WITH recent AS (SELECT b.id, b.title AS name, count(*) total FROM books b) SELECT r.| FROM recent r",
        )?;
        let [source] = cte.relations.as_slice() else {
            anyhow::bail!("Expected one relation")
        };
        assert!(source.derived);
        assert_eq!(source.columns, ["id", "name", "total"]);
        let named = at(
            Engine::Sqlite,
            "WITH summary(code, title) AS (SELECT * FROM dept) SELECT * FROM |",
        )?;
        assert_eq!(tables(&named), ["summary"]);
        assert_eq!(
            named
                .relations
                .first()
                .map(|source| source.columns.join(",")),
            Some("code,title".into())
        );
        let derived = at(
            Engine::Postgres,
            "SELECT q.| FROM (SELECT x AS first_name, t.y FROM src t) AS q",
        )?;
        assert!(
            derived
                .relations
                .iter()
                .any(|source| source.derived && source.columns == ["first_name", "y"])
        );
        Ok(())
    }

    #[test]
    fn ignores_other_statements_comments_and_literals() -> Result<()> {
        for marked in [
            "SELECT 'ab|cd' FROM users",
            "SELECT 'abc|",
            "SELECT 1 -- hi|",
            "SELECT 1 /* hello | */",
            "SELECT 1 /* hello |",
            "SELECT 'a''b|c'",
            "SELECT $$hello |world$$",
        ] {
            let offset = marked.find('|').context("Expected marker")?;
            assert!(
                sql_completion_context(Engine::Postgres, &marked.replace('|', ""), offset)
                    .is_none(),
                "{marked}"
            );
        }
        assert!(at(Engine::Mysql, "SELECT 1 # comment |").is_err());
        let middle = at(
            Engine::Sqlite,
            "SELECT * FROM old; SELECT 'a;b', | FROM active; SELECT * FROM later",
        )?;
        assert_eq!(tables(&middle), ["active"]);
        let right = at(
            Engine::Sqlite,
            "SELECT x FROM left_table UNION ALL SELECT | FROM right_table",
        )?;
        assert_eq!(tables(&right), ["right_table"]);
        assert!(at(Engine::Redis, "SELECT |").is_err());
        assert!(at(Engine::Sqlite, &format!("SELECT {}|", "(".repeat(40))).is_err());
        Ok(())
    }

    #[test]
    fn nested_expressions_and_quoted_names_resolve_in_their_own_scope() -> Result<()> {
        let nested = at(
            Engine::Postgres,
            "SELECT * FROM outside o WHERE (EXISTS (SELECT i.| FROM inside i))",
        )?;
        assert_eq!(tables(&nested), ["inside"]);
        let derived = at(Engine::Postgres, "SELECT * FROM (SELECT | FROM orders) q")?;
        assert_eq!(tables(&derived), ["orders"]);
        let quoted = at(
            Engine::Postgres,
            "SELECT \"A\".| FROM staff AS \"A\" JOIN users AS a ON true",
        )?;
        assert_eq!(tables(&quoted), ["staff"]);
        let cte = at(
            Engine::Postgres,
            "WITH items AS (SELECT | FROM source) SELECT * FROM items",
        )?;
        assert_eq!(tables(&cte), ["source"]);
        Ok(())
    }

    #[test]
    fn vocabulary_follows_the_execution_dialect() -> Result<()> {
        let pg = at(Engine::Postgres, "SELECT |")?;
        assert!(pg.keywords.contains(&"ILIKE"));
        assert!(!pg.functions.contains(&"IFNULL"));
        let sqlite = at(Engine::Sqlite, "SELECT |")?;
        assert!(sqlite.functions.contains(&"SQLITE_VERSION"));
        assert!(!sqlite.functions.contains(&"NOW"));
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let mysql = at(engine, "SELECT |")?;
            assert!(mysql.functions.contains(&"IFNULL"));
            assert!(!mysql.keywords.contains(&"ILIKE"));
        }
        Ok(())
    }
}
