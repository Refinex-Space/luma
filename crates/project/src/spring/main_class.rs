use super::beans::{BeanIndex, Location};
use anyhow::{Context as _, Result};
use lsp::LanguageServer;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Debug)]
pub struct SpringMainClass {
    pub module: String,
    pub ty: String,
    pub location: Location,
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

async fn find(java: &LanguageServer, bean: &super::beans::Bean) -> Result<Option<SpringMainClass>> {
    let uri = lsp::Uri::from_file_path(&bean.location.path)
        .ok()
        .context("Invalid Spring application source")?;
    let params = json!({"textDocument":{"uri":uri}});
    let timeout = Duration::from_secs(10);
    let symbols = java
        .request::<Symbols>(params.clone(), timeout)
        .await
        .into_response()?
        .unwrap_or_default();
    let Some(range) = symbols
        .iter()
        .find(|symbol| {
            symbol["kind"] == 5
                && serde_json::from_value::<lsp::Range>(symbol["selectionRange"].clone()).ok()
                    == Some(bean.location.range)
        })
        .and_then(|symbol| symbol["children"].as_array())
        .and_then(|children| children.iter().find_map(entry))
    else {
        return Ok(None);
    };
    let Some(provider) = java.capabilities().semantic_tokens_provider else {
        return Ok(None);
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
        return Ok(None);
    };
    Ok(
        (public_static(&tokens, &legend, range) == Some(true)).then(|| SpringMainClass {
            module: bean.module.clone(),
            ty: bean.ty.clone(),
            location: Location {
                path: bean.location.path.clone(),
                range,
            },
        }),
    )
}

pub(super) async fn discover(
    java: Arc<LanguageServer>,
    index: Arc<BeanIndex>,
) -> Vec<SpringMainClass> {
    let mut result = Vec::new();
    for bean in index.beans.iter().filter(|bean| bean.boot && !bean.test) {
        match find(&java, bean).await {
            Ok(Some(main)) => result.push(main),
            Ok(None) => {}
            Err(error) => log::warn!("Cannot confirm Spring entry point: {error}"),
        }
    }
    result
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
