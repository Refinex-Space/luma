use super::*;
use sqlparser::{
    dialect::GenericDialect,
    tokenizer::{Token, Tokenizer, Whitespace},
};

pub(super) struct Query {
    pub preview: String,
    pub roots: Vec<(String, Option<String>)>,
    pub paths: Vec<Vec<String>>,
    pub parameters: BTreeSet<String>,
    pub dynamic: bool,
}

fn identifier(token: &Token) -> Option<&str> {
    match token {
        Token::Word(word) => Some(&word.value),
        _ => None,
    }
}
fn keyword(token: Option<&Token>, key: &str) -> bool {
    matches!(token,Some(Token::Word(word)) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(key))
}

impl Query {
    pub fn parse(sql: &str) -> Option<Self> {
        if sql.len() > 64 * 1024 || sql.trim().is_empty() {
            return None;
        }
        let mut preview = String::new();
        let mut tokens = Vec::new();
        let mut dynamic = sql.contains("${") || sql.contains("#{#") || sql.contains("<script>");
        let dialect = GenericDialect {};
        for token in Tokenizer::new(&dialect, sql).tokenize().ok()? {
            if tokens.len() > 8192 {
                return None;
            }
            match &token {
                Token::Whitespace(Whitespace::Space | Whitespace::Tab | Whitespace::Newline) => {
                    if !preview.ends_with(char::is_whitespace) {
                        preview.push(' ');
                    }
                    continue;
                }
                Token::Whitespace(_) => {
                    preview.push(' ');
                    continue;
                }
                Token::SingleQuotedString(_)
                | Token::DoubleQuotedString(_)
                | Token::TripleSingleQuotedString(_)
                | Token::TripleDoubleQuotedString(_)
                | Token::DollarQuotedString(_)
                | Token::SingleQuotedByteStringLiteral(_)
                | Token::DoubleQuotedByteStringLiteral(_)
                | Token::TripleSingleQuotedByteStringLiteral(_)
                | Token::TripleDoubleQuotedByteStringLiteral(_)
                | Token::SingleQuotedRawStringLiteral(_)
                | Token::DoubleQuotedRawStringLiteral(_)
                | Token::TripleSingleQuotedRawStringLiteral(_)
                | Token::TripleDoubleQuotedRawStringLiteral(_)
                | Token::NationalStringLiteral(_)
                | Token::QuoteDelimitedStringLiteral(_)
                | Token::NationalQuoteDelimitedStringLiteral(_)
                | Token::EscapedStringLiteral(_)
                | Token::UnicodeStringLiteral(_)
                | Token::HexStringLiteral(_) => preview.push_str("'…'"),
                Token::Number(_, _) => preview.push('?'),
                _ => preview.push_str(&token.to_string()),
            }
            tokens.push(token);
        }
        if tokens.is_empty() {
            return None;
        }
        let mut roots = Vec::new();
        let mut paths = Vec::new();
        let mut parameters = BTreeSet::new();
        let mut cursor = 0;
        let mut depth = 0usize;
        let mut in_from = false;
        while let Some(token) = tokens.get(cursor) {
            let root = keyword(Some(token), "from")
                || keyword(Some(token), "join")
                || keyword(Some(token), "update")
                || keyword(Some(token), "into") && cursor > 0
                || in_from && depth == 0 && *token == Token::Comma;
            if matches!(token, Token::LParen) {
                depth += 1;
            }
            if matches!(token, Token::RParen) {
                depth = depth.saturating_sub(1);
            }
            if [
                "where",
                "group",
                "order",
                "set",
                "on",
                "having",
                "values",
                "returning",
            ]
            .iter()
            .any(|k| keyword(Some(token), k))
            {
                in_from = false;
            }
            if *token == Token::Colon
                && let Some(name) = tokens.get(cursor + 1).and_then(identifier)
            {
                parameters.insert(name.to_owned());
                cursor += 2;
                continue;
            }
            if root {
                in_from = depth == 0;
                if depth > 0 {
                    dynamic = true;
                }
                cursor += 1;
                if keyword(tokens.get(cursor), "fetch") {
                    cursor += 1;
                }
            }
            let Some(first) = tokens.get(cursor).and_then(identifier) else {
                if root {
                    dynamic = true;
                }
                cursor += 1;
                continue;
            };
            if root && matches!(tokens.get(cursor),Some(Token::Word(w)) if w.quote_style.is_some())
            {
                dynamic = true;
            }
            let mut parts = vec![first.to_owned()];
            cursor += 1;
            while tokens.get(cursor) == Some(&Token::Period)
                && let Some(name) = tokens.get(cursor + 1).and_then(identifier)
            {
                if parts.len() >= 16 {
                    return None;
                }
                if root
                    && matches!(tokens.get(cursor+1),Some(Token::Word(w)) if w.quote_style.is_some())
                {
                    dynamic = true;
                }
                parts.push(name.to_owned());
                cursor += 2;
            }
            if root {
                if keyword(tokens.get(cursor), "as") {
                    cursor += 1;
                }
                let alias = tokens.get(cursor).and_then(|next| {
                    let name = identifier(next)?;
                    (![
                        "where",
                        "group",
                        "order",
                        "set",
                        "on",
                        "join",
                        "inner",
                        "left",
                        "right",
                        "full",
                        "cross",
                        "outer",
                        "fetch",
                        "having",
                        "values",
                        "returning",
                        "union",
                        "limit",
                        "offset",
                        "using",
                        "with",
                    ]
                    .iter()
                    .any(|k| keyword(Some(next), k)))
                    .then(|| name.to_owned())
                });
                roots.push((parts.join("."), alias));
            } else if parts.len() > 1 {
                paths.push(parts);
            }
            if roots.len() > 32 || paths.len() > 128 || parameters.len() > 128 {
                return None;
            }
        }
        if preview.len() > 8192 {
            preview.truncate(preview.floor_char_boundary(8192));
            preview.push('…');
            dynamic = true;
        }
        Some(Self {
            preview,
            roots,
            paths,
            parameters,
            dynamic,
        })
    }

    pub fn native_table(&self) -> Option<Table> {
        let [(name, _)] = self.roots.as_slice() else {
            return None;
        };
        let mut parts = name.rsplit('.');
        let table = parts.next()?;
        let schema = parts.next().map(str::to_owned);
        let catalog = parts.next().map(str::to_owned);
        if parts.next().is_some() || table.is_empty() || self.dynamic {
            return None;
        }
        Some(Table {
            name: table.to_owned(),
            schema,
            catalog,
            column: None,
            explicit: true,
        })
    }
}

fn pieces<'a>(s: &'a str, delimiters: &[&str]) -> Vec<&'a str> {
    let mut rest = s;
    let mut parts = Vec::new();
    for (index, _) in s.char_indices() {
        let offset = s.len() - rest.len();
        if index <= offset {
            continue;
        }
        let Some(tail) = s.get(index..) else { continue };
        if let Some(op) = delimiters.iter().find(|op| {
            tail.strip_prefix(**op)
                .and_then(|next| next.chars().next())
                .is_some_and(char::is_uppercase)
        }) {
            if let Some(part) = s.get(offset..index) {
                parts.push(part);
            }
            rest = tail.strip_prefix(op).unwrap_or(tail);
        }
    }
    if !rest.is_empty() {
        parts.push(rest);
    }
    parts
}

pub(super) fn derived(method: &str) -> Option<Vec<&str>> {
    let by = method.find("By")?;
    let subject = method.get(..by)?;
    if ![
        "find", "read", "get", "query", "search", "stream", "count", "exists", "delete", "remove",
    ]
    .iter()
    .any(|prefix| {
        subject
            .strip_prefix(*prefix)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with(char::is_uppercase))
    }) {
        return None;
    }
    let rest = method.get(by + 2..)?;
    let (where_clause, order) = rest.split_once("OrderBy").unwrap_or((rest, ""));
    let predicate = where_clause
        .trim_end_matches("AllIgnoreCase")
        .trim_end_matches("AllIgnoringCase");
    let mut result = Vec::new();
    for part in pieces(predicate, &["And", "Or"]) {
        let part = part
            .trim_end_matches("IgnoreCase")
            .trim_end_matches("IgnoringCase");
        let suffix = [
            "IsNotNull",
            "IsNull",
            "NotNull",
            "Null",
            "IsNotEmpty",
            "IsEmpty",
            "NotEmpty",
            "Empty",
            "IsLessThanEqual",
            "LessThanEqual",
            "IsGreaterThanEqual",
            "GreaterThanEqual",
            "IsLessThan",
            "LessThan",
            "IsGreaterThan",
            "GreaterThan",
            "IsBetween",
            "Between",
            "IsAfter",
            "After",
            "IsBefore",
            "Before",
            "IsNotLike",
            "NotLike",
            "IsLike",
            "Like",
            "IsStartingWith",
            "StartingWith",
            "StartsWith",
            "IsEndingWith",
            "EndingWith",
            "EndsWith",
            "IsNotContaining",
            "NotContaining",
            "NotContains",
            "IsContaining",
            "Containing",
            "Contains",
            "IsNotIn",
            "NotIn",
            "IsIn",
            "In",
            "MatchesRegex",
            "Matches",
            "Regex",
            "IsTrue",
            "True",
            "IsFalse",
            "False",
            "IsNot",
            "Not",
            "Equals",
            "Is",
        ]
        .into_iter()
        .find_map(|suffix| part.strip_suffix(suffix).filter(|base| !base.is_empty()));
        result.push(suffix.unwrap_or(part));
    }
    for part in pieces(order, &["Asc", "Desc"]) {
        result.push(
            part.strip_suffix("Desc")
                .or_else(|| part.strip_suffix("Asc"))
                .unwrap_or(part),
        );
    }
    (result.len() <= 64).then_some(result)
}

pub(super) fn uncapitalize(value: &str) -> String {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if chars.as_str().starts_with(char::is_uppercase) && first.is_uppercase() {
        return value.to_owned();
    }
    first.to_lowercase().chain(chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binding_paths_ignore_literals_comments_and_separate_ordering() {
        let query=Query::parse("select c from Customer AS c where c.login=:login and c.label='from Wrong w' /* join Wrong w */").expect("query");
        assert_eq!(query.roots, vec![("Customer".into(), Some("c".into()))]);
        assert_eq!(query.parameters, BTreeSet::from(["login".into()]));
        assert!(!query.preview.contains("Wrong"));
        assert_eq!(
            derived("findByLoginAndOrganization_NameOrderByIdDesc"),
            Some(vec!["Login", "Organization_Name", "Id"])
        );
        assert_eq!(
            derived("countDistinctByEmailIgnoreCaseOrStatusNotIn"),
            Some(vec!["Email", "Status"])
        );
        assert!(derived("customByValue").is_none());
    }
}
