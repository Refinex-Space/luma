use anyhow::{Context as _, Result, ensure};
use database_core::{
    Page,
    elastic_discover::{Search, Summary},
};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

pub(super) struct Results {
    pub documents: Vec<Document>,
    pub total: u64,
    pub lower_bound: bool,
    pub took_ms: u64,
    pub next: Option<u64>,
}

pub(super) struct Document {
    pub id: String,
    pub sequence: Option<String>,
    pub term: Option<String>,
    pub source: Payload,
}

pub(super) enum Payload {
    Full(String),
    Truncated,
    Unavailable,
}

impl Results {
    pub fn read(index: &str, search: &Search, page: Page) -> Result<Self> {
        let Some(Summary::Search {
            index: actual,
            total,
            lower_bound,
            took_ms,
        }) = page.elastic
        else {
            anyhow::bail!("Incomplete search results");
        };
        let count = page.rows.len();
        ensure!(
            count == 0 || actual.as_deref() == Some(index),
            "Search returned another index"
        );
        ensure!(
            count as u64 <= search.size
                && (lower_bound
                    || count as u64 == search.size.min(total.saturating_sub(search.offset))),
            "Incomplete search results"
        );
        let mut documents = Vec::with_capacity(count);
        for row in page.rows {
            let [Some(id), sequence, term, source]: [Option<String>; 4] = row
                .try_into()
                .map_err(|_| anyhow::anyhow!("Incomplete search results"))?
            else {
                anyhow::bail!("Incomplete search results")
            };
            let source = match source {
                None => Payload::Unavailable,
                Some(raw) if page.truncated && raw.ends_with('…') => Payload::Truncated,
                Some(raw) => {
                    serde_json::from_str::<&RawValue>(&raw).context("Invalid document JSON")?;
                    Payload::Full(raw)
                }
            };
            documents.push(Document {
                id,
                sequence,
                term,
                source,
            });
        }
        Ok(Self {
            documents,
            total,
            lower_bound,
            took_ms,
            next: search.next(count, total, lower_bound),
        })
    }
}

impl Payload {
    pub fn raw(&self) -> Option<&str> {
        match self {
            Self::Full(raw) => Some(raw),
            _ => None,
        }
    }

    pub fn cell(&self, path: &str) -> Option<String> {
        let value = project(self.raw()?, path, 0)?;
        if value.starts_with('"') {
            let text = serde_json::from_str::<String>(&value).ok()?;
            Some(if text.is_empty() { "\"\"".into() } else { text })
        } else {
            Some(value)
        }
    }

    pub fn pretty(&self) -> Option<String> {
        // Re-serializing a Value would round decimals, collapse duplicate keys and rewrite escapes.
        let raw = self.raw()?;
        let mut formatted = String::new();
        let mut quoted = false;
        let mut escaped = false;
        let mut depth = 0usize;
        let mut characters = raw.chars().peekable();
        let newline = |output: &mut String, depth: usize| {
            output.push('\n');
            output.push_str(&"  ".repeat(depth.min(32)));
        };
        while let Some(character) = characters.next() {
            if quoted {
                formatted.push(character);
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    quoted = false;
                }
                continue;
            }
            match character {
                '"' => {
                    quoted = true;
                    formatted.push(character);
                }
                '{' | '[' => {
                    formatted.push(character);
                    while characters.peek().is_some_and(char::is_ascii_whitespace) {
                        characters.next();
                    }
                    if characters
                        .peek()
                        .is_some_and(|next| matches!(next, '}' | ']'))
                    {
                        formatted.push(characters.next()?);
                    } else {
                        depth += 1;
                        newline(&mut formatted, depth);
                    }
                }
                '}' | ']' => {
                    depth = depth.checked_sub(1)?;
                    newline(&mut formatted, depth);
                    formatted.push(character);
                }
                ',' => {
                    formatted.push(',');
                    newline(&mut formatted, depth);
                }
                ':' => formatted.push_str(": "),
                other if other.is_ascii_whitespace() => {}
                other => formatted.push(other),
            }
        }
        Some(formatted)
    }
}

fn project(raw: &str, path: &str, depth: usize) -> Option<String> {
    // RawValue does not impose serde_json's usual recursion limit on nested arrays.
    if depth >= 64 {
        return Some("…".to_owned());
    }
    if raw.starts_with('[') {
        let values = serde_json::from_str::<Vec<&RawValue>>(raw).ok()?;
        let cells = values
            .into_iter()
            .filter_map(|value| project(value.get(), path, depth + 1))
            .collect::<Vec<_>>();
        return (!cells.is_empty()).then(|| format!("[{}]", cells.join(", ")));
    }
    let object = serde_json::from_str::<BTreeMap<String, &RawValue>>(raw).ok()?;
    if let Some(value) = object.get(path) {
        return Some(value.get().to_owned());
    }
    let (key, rest) = path.split_once('.')?;
    project(object.get(key)?.get(), rest, depth + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precision_escapes_and_nested_projection_survive_detail_view() -> Result<()> {
        let raw = r#"{"price":123456789012345678.9012, "customer":{"city":"北京","details": [  ]},"lines":[{"sku":1}, {}, {"sku":3}],"text":"a\",:{}[ ]\\b", "a.b":null, "dup":1,"dup":2}"#;
        let payload = Payload::Full(raw.into());
        assert_eq!(payload.cell("customer.city").as_deref(), Some("北京"));
        assert_eq!(
            payload.cell("price").as_deref(),
            Some("123456789012345678.9012")
        );
        assert_eq!(payload.cell("lines.sku").as_deref(), Some("[1, 3]"));
        assert_eq!(payload.cell("a.b").as_deref(), Some("null"));
        assert_eq!(payload.cell("missing"), None);
        let pretty = payload.pretty().context("Missing JSON")?;
        assert!(pretty.contains("123456789012345678.9012"));
        assert!(pretty.contains("\n    \"details\": []"));
        assert_eq!(pretty.matches("\"dup\"").count(), 2);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&pretty)?,
            serde_json::from_str::<serde_json::Value>(raw)?
        );
        assert_eq!(payload.raw(), Some(raw));
        Ok(())
    }

    #[test]
    fn truncated_and_disabled_sources_cannot_be_copied() -> Result<()> {
        let mut page = Page {
            elastic: Some(Summary::Search {
                index: Some("orders".to_owned()),
                total: 3,
                lower_bound: false,
                took_ms: 4,
            }),
            ..Default::default()
        };
        for source in [
            Some(format!(
                r#"{{"a":"{}"}}"#,
                "x".repeat(database_core::MAX_CELL)
            )),
            None,
            Some(r#"{"a":"…"}"#.into()),
        ] {
            page.push(vec![Some("id".into()), None, None, source]);
        }
        assert!(page.truncated);
        assert!(Results::read("other", &Search::default(), page.clone()).is_err());
        let result = Results::read("orders", &Search::default(), page)?;
        let [truncated, missing, full] = result.documents.as_slice() else {
            anyhow::bail!("Missing rows")
        };
        assert!(matches!(truncated.source, Payload::Truncated));
        assert!(matches!(missing.source, Payload::Unavailable));
        assert!(truncated.source.raw().is_none() && missing.source.raw().is_none());
        assert_eq!(full.source.raw(), Some(r#"{"a":"…"}"#));
        Ok(())
    }
}
