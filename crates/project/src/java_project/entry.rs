use anyhow::{Context as _, Result};
use lsp::LanguageServer;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

pub(crate) struct MainMethod {
    pub class: String,
    pub class_range: lsp::Range,
    pub method_range: lsp::Range,
}

enum Symbols {}
impl lsp::request::Request for Symbols {
    type Params = Value;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = "textDocument/documentSymbol";
}
enum Tokens {}
impl lsp::request::Request for Tokens {
    type Params = Value;
    type Result = Option<lsp::SemanticTokens>;
    const METHOD: &'static str = "textDocument/semanticTokens/full";
}

fn entry(method: &Value) -> Option<lsp::Range> {
    if method["kind"] != 6
        || !matches!(
            method["name"].as_str()?,
            "main(String[])"
                | "main(String...)"
                | "main(java.lang.String[])"
                | "main(java.lang.String...)"
        )
        || method["detail"].as_str()?.trim() != ": void"
    {
        return None;
    }
    serde_json::from_value(method["selectionRange"].clone()).ok()
}

fn public_static(
    tokens: &lsp::SemanticTokens,
    legend: &lsp::SemanticTokensLegend,
    range: lsp::Range,
) -> Option<bool> {
    let mut line = 0u32;
    let mut column = 0u32;
    let mut required = 0u32;
    for name in ["public", "static", "declaration"] {
        let bit = legend
            .token_modifiers
            .iter()
            .position(|modifier| modifier.as_str() == name)?;
        required |= 1u32.checked_shl(bit.try_into().ok()?)?;
    }
    if !tokens.data.len().is_multiple_of(5) {
        return None;
    }
    for &[delta_line, delta_start, length, kind, flags] in tokens.data.as_chunks::<5>().0 {
        line = line.checked_add(delta_line)?;
        if delta_line > 0 {
            column = 0;
        }
        column = column.checked_add(delta_start)?;
        if lsp::Position::new(line, column) == range.start
            && length == 4
            && legend.token_types.get(kind as usize)?.as_str() == "method"
        {
            return Some(flags & required == required);
        }
    }
    None
}

fn candidates(symbols: &[Value], prefix: &str, methods: &mut Vec<MainMethod>, depth: usize) {
    if depth > 32 || methods.len() >= 256 {
        return;
    }
    for symbol in symbols {
        if !matches!(symbol["kind"].as_u64(), Some(5 | 10 | 11 | 23)) {
            continue;
        }
        let (Some(name), Some(children), Ok(class_range)) = (
            symbol["name"].as_str(),
            symbol["children"].as_array(),
            serde_json::from_value::<lsp::Range>(symbol["selectionRange"].clone()),
        ) else {
            continue;
        };
        let name = name.split('<').next().unwrap_or_default();
        if !super::package_part(name) {
            continue;
        }
        let class = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}${name}")
        };
        for method_range in children.iter().filter_map(entry) {
            if methods.len() == 256 {
                return;
            }
            methods.push(MainMethod {
                class: class.clone(),
                class_range,
                method_range,
            });
        }
        candidates(children, &class, methods, depth + 1);
    }
}

pub(crate) async fn main_methods(java: &LanguageServer, path: &Path) -> Result<Vec<MainMethod>> {
    let uri = lsp::Uri::from_file_path(path)
        .ok()
        .context("Invalid Java application source")?;
    let params = json!({"textDocument":{"uri":uri}});
    let timeout = Duration::from_secs(10);
    let symbols = java
        .request::<Symbols>(params.clone(), timeout)
        .await
        .into_response()?
        .unwrap_or_default();
    let mut results = Vec::new();
    candidates(&symbols, "", &mut results, 0);
    if results.is_empty() {
        return Ok(results);
    }
    let Some(provider) = java.capabilities().semantic_tokens_provider else {
        return Ok(Vec::new());
    };
    let legend = match provider {
        lsp::SemanticTokensServerCapabilities::SemanticTokensOptions(options) => options.legend,
        lsp::SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(options) => {
            options.semantic_tokens_options.legend
        }
    };
    let Some(tokens) = java
        .request::<Tokens>(params, timeout)
        .await
        .into_response()?
    else {
        return Ok(Vec::new());
    };
    results.retain(|method| public_static(&tokens, &legend, method.method_range) == Some(true));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spring_main_checks_jdt_modifiers_and_signature() {
        let mut method = json!({"name":"main(String[])","kind":6,"detail":" : void","selectionRange":{"start":{"line":23,"character":20},"end":{"line":23,"character":24}}});
        let range = entry(&method).expect("Java main");
        let legend = lsp::SemanticTokensLegend {
            token_types: vec!["method".into()],
            token_modifiers: [
                "abstract",
                "static",
                "readonly",
                "deprecated",
                "declaration",
                "documentation",
                "public",
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
        };
        for (flags, expected) in [(82, true), (80, false), (18, false), (66, false)] {
            let tokens = serde_json::from_value(json!({"data":[23,20,4,0,flags]})).expect("tokens");
            assert_eq!(public_static(&tokens, &legend, range), Some(expected));
        }
        method["name"] = json!("main(int)");
        assert!(entry(&method).is_none());
    }
}
