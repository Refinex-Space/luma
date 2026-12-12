use std::ops::Range;

use sqlparser::{
    ast::Statement,
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace},
};

use crate::{Engine, MAX_CELL};

#[derive(Clone, Debug, Default)]
pub struct SqlAnalysis {
    pub highlights: Vec<(Range<usize>, &'static str)>,
    pub diagnostic: Option<SqlDiagnostic>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlDiagnostic {
    pub message: &'static str,
    pub range: Range<usize>,
    pub line: usize,
    pub column: usize,
}

const COMPLEX: &str = "SQL statement too complex";
const UNSAFE_FORMAT: &str = "Cannot safely format this SQL statement";

pub(super) struct Input {
    dialect: &'static dyn Dialect,
    pub(super) tokens: Vec<TokenWithSpan>,
    positions: Vec<(Location, usize)>,
    diagnostic: Option<SqlDiagnostic>,
}

impl Input {
    pub(super) fn new(engine: Engine, sql: &str) -> Result<Self, SqlDiagnostic> {
        let initial = |message| SqlDiagnostic {
            message,
            range: 0..0,
            line: 1,
            column: 1,
        };
        let dialect: &dyn Dialect = match engine {
            Engine::Sqlite => &SQLiteDialect {},
            Engine::Postgres => &PostgreSqlDialect {},
            Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
            _ => return Err(initial("SQL dialect unavailable")),
        };
        if sql.len() > MAX_CELL {
            return Err(initial(COMPLEX));
        }
        // sqlparser locations are one-based Unicode character counts, while editor
        // decorations use byte offsets. Include EOF for incomplete input and final tokens.
        let mut positions = Vec::with_capacity(sql.len() + 1);
        let mut location = Location::new(1, 1);
        for (offset, character) in sql.char_indices() {
            positions.push((location, offset));
            if character == '\n' {
                location.line += 1;
                location.column = 1;
            } else {
                location.column += 1;
            }
        }
        positions.push((location, sql.len()));
        let mut tokens = Vec::new();
        let error = Tokenizer::new(dialect, sql)
            .tokenize_with_location_into_buf(&mut tokens)
            .err();
        if tokens.len() > 1024 {
            return Err(initial(COMPLEX));
        }
        let mut input = Self {
            dialect,
            tokens,
            positions,
            diagnostic: None,
        };
        if let Some(error) = error {
            input.diagnostic =
                Some(input.error("Unterminated or invalid SQL token", error.location));
        }
        Ok(input)
    }

    pub(super) fn offset(&self, location: Location) -> usize {
        self.positions
            .binary_search_by_key(&location, |(position, _)| *position)
            .ok()
            .and_then(|index| self.positions.get(index))
            .or_else(|| self.positions.last())
            .map_or(0, |(_, byte)| *byte)
    }

    fn range(&self, token: &TokenWithSpan) -> Range<usize> {
        self.offset(token.span.start)..self.offset(token.span.end)
    }

    fn error(&self, message: &'static str, mut location: Location) -> SqlDiagnostic {
        if location.line == 0
            && let Some(&(end, _)) = self.positions.last()
        {
            location = end;
        }
        let start = self.offset(location);
        let end = self
            .tokens
            .iter()
            .find(|token| token.span.start == location)
            .map(|token| self.offset(token.span.end))
            .unwrap_or_else(|| {
                self.offset(Location::new(
                    location.line,
                    location.column.saturating_add(1),
                ))
            });
        SqlDiagnostic {
            message,
            range: start..end.max(start),
            line: location.line as usize,
            column: location.column as usize,
        }
    }

    pub(super) fn parse(&self) -> Result<Vec<Statement>, SqlDiagnostic> {
        if let Some(error) = &self.diagnostic {
            return Err(error.clone());
        }
        let mut parser = Parser::new(self.dialect)
            .with_recursion_limit(32)
            .with_tokens_with_locations(self.tokens.clone());
        parser.parse_statements().map_err(|error| {
            // Parser errors include raw SQL tokens. Share only the source position.
            let location = match &error {
                ParserError::ParserError(message) => message
                    .rsplit_once(" at Line: ")
                    .and_then(|(_, position)| position.split_once(", Column: "))
                    .and_then(|(line, column)| {
                        Some(Location::new(line.parse().ok()?, column.parse().ok()?))
                    }),
                _ => None,
            }
            .unwrap_or_else(|| parser.peek_token_ref().span.start);
            self.error(
                if matches!(error, ParserError::RecursionLimitExceeded) {
                    COMPLEX
                } else {
                    "Invalid SQL syntax"
                },
                location,
            )
        })
    }
}

fn is_comment(token: &Token) -> bool {
    matches!(
        token,
        Token::Whitespace(Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_))
    )
}

fn category(token: &Token, next: Option<&Token>) -> Option<&'static str> {
    Some(match token {
        Token::Word(word) if word.quote_style.is_some() => "property",
        Token::Word(word) => match word.keyword {
            Keyword::TRUE | Keyword::FALSE => "boolean",
            Keyword::INT
            | Keyword::INTEGER
            | Keyword::BIGINT
            | Keyword::FLOAT
            | Keyword::NUMERIC
            | Keyword::DECIMAL
            | Keyword::VARCHAR
            | Keyword::CHAR
            | Keyword::TEXT
            | Keyword::BOOLEAN
            | Keyword::BLOB
            | Keyword::DATE
            | Keyword::TIMESTAMP
            | Keyword::JSON
            | Keyword::JSONB => "type",
            Keyword::SELECT
            | Keyword::DISTINCT
            | Keyword::FROM
            | Keyword::WHERE
            | Keyword::GROUP
            | Keyword::BY
            | Keyword::HAVING
            | Keyword::ORDER
            | Keyword::LIMIT
            | Keyword::OFFSET
            | Keyword::UNION
            | Keyword::ALL
            | Keyword::AS
            | Keyword::WITH
            | Keyword::RECURSIVE
            | Keyword::JOIN
            | Keyword::LEFT
            | Keyword::RIGHT
            | Keyword::FULL
            | Keyword::CROSS
            | Keyword::INNER
            | Keyword::OUTER
            | Keyword::ON
            | Keyword::USING
            | Keyword::AND
            | Keyword::OR
            | Keyword::NOT
            | Keyword::IS
            | Keyword::NULL
            | Keyword::IN
            | Keyword::EXISTS
            | Keyword::BETWEEN
            | Keyword::LIKE
            | Keyword::ILIKE
            | Keyword::ASC
            | Keyword::DESC
            | Keyword::CASE
            | Keyword::WHEN
            | Keyword::THEN
            | Keyword::ELSE
            | Keyword::END
            | Keyword::EXPLAIN
            | Keyword::INSERT
            | Keyword::INTO
            | Keyword::VALUES
            | Keyword::UPDATE
            | Keyword::SET
            | Keyword::DELETE
            | Keyword::RETURNING
            | Keyword::CREATE
            | Keyword::ALTER
            | Keyword::DROP
            | Keyword::TABLE
            | Keyword::INDEX
            | Keyword::VIEW
            | Keyword::PRIMARY
            | Keyword::KEY
            | Keyword::FOREIGN
            | Keyword::REFERENCES
            | Keyword::UNIQUE
            | Keyword::DEFAULT
            | Keyword::IF => "keyword",
            _ if matches!(next, Some(Token::LParen)) => "function",
            _ => "variable",
        },
        Token::Number(..) => "number",
        Token::SingleQuotedString(_)
        | Token::DoubleQuotedString(_)
        | Token::HexStringLiteral(_)
        | Token::NationalStringLiteral(_)
        | Token::DollarQuotedString(_)
        | Token::EscapedStringLiteral(_)
        | Token::UnicodeStringLiteral(_) => "string",
        token if is_comment(token) => "comment",
        Token::Placeholder(_) => "variable",
        Token::Whitespace(_)
        | Token::SemiColon
        | Token::Period
        | Token::LParen
        | Token::RParen
        | Token::Comma
        | Token::EOF
        | Token::CopyData { .. } => return None,
        _ => "operator",
    })
}

pub fn analyze_sql(engine: Engine, sql: &str) -> SqlAnalysis {
    let input = match Input::new(engine, sql) {
        Ok(input) => input,
        Err(error) => {
            return SqlAnalysis {
                diagnostic: Some(error),
                ..SqlAnalysis::default()
            };
        }
    };
    let mut highlights = Vec::new();
    let mut tokens = input
        .tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)) || is_comment(&token.token))
        .peekable();
    let mut end = 0;
    while let Some(token) = tokens.next() {
        let range = input.range(token);
        if range.start >= end
            && !range.is_empty()
            && let Some(name) = category(&token.token, tokens.peek().map(|next| &next.token))
        {
            end = range.end;
            highlights.push((range, name));
        }
    }
    SqlAnalysis {
        highlights,
        diagnostic: input.parse().err(),
    }
}

pub fn format_sql_script(engine: Engine, sql: &str) -> Result<String, SqlDiagnostic> {
    let input = Input::new(engine, sql)?;
    let original = input.parse()?;
    if original.len() <= 1 {
        return format_sql(engine, sql);
    }
    let refused = || input.error(UNSAFE_FORMAT, Location::new(1, 1));
    let ranges = super::console::sql_statement_ranges(engine, sql).map_err(|_| refused())?;
    if ranges.len() != original.len() {
        return Err(refused());
    }
    let mut formatted = String::with_capacity(sql.len());
    for range in ranges {
        let statement = sql.get(range.clone()).ok_or_else(refused)?;
        if !formatted.is_empty() {
            formatted.push_str(";\n\n");
        }
        let result = format_sql(engine, statement).map_err(|error| {
            let byte = range.start + error.range.start;
            input
                .positions
                .get(
                    input
                        .positions
                        .partition_point(|(_, offset)| *offset < byte),
                )
                .map_or_else(refused, |(location, _)| {
                    input.error(error.message, *location)
                })
        })?;
        formatted.push_str(&result);
    }
    if sql.trim_end().ends_with(';') {
        formatted.push(';');
    }
    if Input::new(engine, &formatted)?.parse()? != original {
        return Err(refused());
    }
    Ok(formatted)
}

pub fn format_sql(engine: Engine, sql: &str) -> Result<String, SqlDiagnostic> {
    let input = Input::new(engine, sql)?;
    let first = Location::new(1, 1);
    let original = input.parse()?;
    if original.len() != 1 {
        return Err(input.error("Format one SQL statement at a time", first));
    }
    let refused = || input.error(UNSAFE_FORMAT, first);
    // Executable MySQL hints can be expanded by the lexer and never appear as comments.
    if input.tokens.iter().any(|token| is_comment(&token.token))
        || sql.contains("/*")
        || super::policy::classify(engine, sql).is_err()
    {
        return Err(refused());
    }

    let mut output = String::with_capacity(sql.len());
    let mut depth = 0usize;
    let mut previous: Option<&Token> = None;
    let mut previous_end = 0;
    for token in input
        .tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
    {
        let range = input.range(token);
        let text = sql.get(range.clone()).ok_or_else(refused)?;
        let mut newline = false;
        let mut uppercase = false;
        if let Token::Word(word) = &token.token {
            uppercase = matches!(category(&token.token, None), Some("keyword" | "boolean"));
            newline = depth == 0
                && matches!(
                    word.keyword,
                    Keyword::FROM
                        | Keyword::WHERE
                        | Keyword::GROUP
                        | Keyword::ORDER
                        | Keyword::HAVING
                        | Keyword::LIMIT
                        | Keyword::OFFSET
                        | Keyword::UNION
                        | Keyword::RETURNING
                        | Keyword::VALUES
                        | Keyword::SET
                        | Keyword::LEFT
                        | Keyword::RIGHT
                        | Keyword::INNER
                        | Keyword::CROSS
                        | Keyword::FULL
                );
        }
        let attach = matches!(
            token.token,
            Token::Comma | Token::SemiColon | Token::RParen | Token::Period | Token::DoubleColon
        ) || matches!(
            previous,
            Some(Token::LParen | Token::Period | Token::DoubleColon)
        ) || matches!(
            (&token.token, previous),
            (Token::LParen, Some(Token::Word(_)))
        ) && range.start == previous_end;
        if !output.is_empty() && !attach {
            output.push(if newline { '\n' } else { ' ' });
        }
        if uppercase {
            output.push_str(&text.to_ascii_uppercase());
        } else {
            output.push_str(text);
        }
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        previous = Some(&token.token);
        previous_end = range.end;
    }
    // Round-trip the candidate to catch identifier case changes, token merges and
    // precedence changes before it can replace the buffer.
    if Input::new(engine, &output)?
        .parse()
        .map_err(|_| refused())?
        != original
        || super::policy::classify(engine, &output).is_err()
    {
        return Err(refused());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_highlights_are_source_byte_ranges() {
        let sql = "-- 表\r\nSELECT count(*), '🚀' FROM \"用户\" WHERE id = 2";
        let analysis = analyze_sql(Engine::Postgres, sql);
        assert_eq!(analysis.diagnostic, None);
        let tokens = analysis
            .highlights
            .iter()
            .map(|(range, kind)| (sql.get(range.clone()), *kind))
            .collect::<Vec<_>>();
        for pair in [
            ("SELECT", "keyword"),
            ("count", "function"),
            ("'🚀'", "string"),
            ("\"用户\"", "property"),
            ("2", "number"),
        ] {
            assert!(tokens.contains(&(Some(pair.0), pair.1)), "{tokens:?}");
        }
        assert!(tokens.iter().any(|(_, kind)| *kind == "comment"));
    }

    #[test]
    fn incomplete_input_keeps_valid_highlights_and_reports_safe_locations() -> anyhow::Result<()> {
        let sql = "SELECT '🚀',\n  'unfinished";
        let analysis = analyze_sql(Engine::Sqlite, sql);
        assert!(!analysis.highlights.is_empty());
        let error = analysis
            .diagnostic
            .ok_or_else(|| anyhow::anyhow!("Invalid token must be reported"))?;
        assert_eq!(error.line, 2);
        assert!(sql.get(error.range).is_some());
        assert!(!error.message.contains("unfinished"));

        let sql = "SELECT '🚀'\nFROM )";
        let error = analyze_sql(Engine::Postgres, sql)
            .diagnostic
            .ok_or_else(|| anyhow::anyhow!("Invalid syntax must be reported"))?;
        assert_eq!((error.line, error.column), (2, 6));
        assert_eq!(sql.get(error.range), Some(")"));
        Ok(())
    }

    #[test]
    fn formats_dialect_statements_without_rewriting_literals_or_identifiers()
    -> Result<(), SqlDiagnostic> {
        for (engine, identifier) in [
            (Engine::Sqlite, "\"用户\""),
            (Engine::Postgres, "\"用户\""),
            (Engine::Mysql, "`用户`"),
            (Engine::Mariadb, "`用户`"),
        ] {
            let original = format!(
                "select  id,count(*) from {identifier} where title='It''s  OK' group by id;"
            );
            let formatted = format_sql(engine, &original)?;
            assert_eq!(
                formatted,
                format!(
                    "SELECT id, count(*)\nFROM {identifier}\nWHERE title = 'It''s  OK'\nGROUP BY id;"
                )
            );
            assert_eq!(format_sql(engine, &formatted)?, formatted);
        }
        Ok(())
    }

    #[test]
    fn formats_complete_scripts_atomically_with_source_positions() -> Result<(), SqlDiagnostic> {
        for engine in [
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Sqlite,
        ] {
            let input = "select  '书'; select  id from books where id=2;";
            let formatted = format_sql_script(engine, input)?;
            assert_eq!(
                formatted,
                "SELECT '书';\n\nSELECT id\nFROM books\nWHERE id = 2;"
            );
            assert_eq!(format_sql_script(engine, &formatted)?, formatted);
            let invalid = "SELECT '书';\n  SELECT /* keep */ 42;";
            let problem = format_sql_script(engine, invalid).expect_err("do not drop comments");
            assert_eq!((problem.line, problem.column), (2, 3));
            assert_eq!(invalid.get(problem.range), Some("SELECT"));
            assert!(format_sql_script(engine, &"SELECT 1;".repeat(17)).is_err());
        }
        Ok(())
    }

    #[test]
    fn declines_comments_multiple_statements_and_excessive_input() {
        for sql in [
            "SELECT 1 -- trailing",
            "SELECT /* keep */ 1",
            "SELECT 1 /*! LIMIT 1 */",
            "SELECT 1; SELECT 2",
            "SELECT 'unfinished",
        ] {
            assert!(format_sql(Engine::Mysql, sql).is_err());
        }
        assert!(
            analyze_sql(Engine::Sqlite, &" ".repeat(MAX_CELL + 1))
                .diagnostic
                .is_some()
        );
        assert!(
            analyze_sql(Engine::Postgres, &"1+".repeat(1025))
                .diagnostic
                .is_some()
        );
        assert!(format_sql(Engine::Redis, "SELECT 1").is_err());
    }
}
