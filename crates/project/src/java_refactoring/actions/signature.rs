use super::{Form, MAX_FIELD, Operation, Origin, array, identifier, incomplete, invalid, text};
use anyhow::{Context as _, Result, bail, ensure};
use i18n::t;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SignatureParameter {
    /// The index supplied by JDT before reordering. New parameters have no source argument.
    pub original_index: Option<usize>,
    pub parameter_type: String,
    pub name: String,
    pub default_value: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureField {
    Name,
    Visibility,
    ReturnType,
    ParameterType(usize),
    ParameterName(usize),
    DefaultValue(usize),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignatureDraft {
    pub name: String,
    pub visibility: String,
    pub return_type: String,
    pub parameters: Vec<SignatureParameter>,
    // Retain the exact response, including opaque handles and parameter metadata.
    original: Arc<Value>,
}

impl Form {
    pub fn is_signature(&self) -> bool {
        self.signature().is_some()
    }

    pub fn signature(&self) -> Option<&SignatureDraft> {
        match &self.operation {
            Operation::Signature(signature) => Some(signature),
            _ => None,
        }
    }

    pub fn set_signature(&mut self, draft: SignatureDraft) -> Result<()> {
        let Operation::Signature(current) = &mut self.operation else {
            bail!(invalid());
        };
        ensure!(Arc::ptr_eq(&current.original, &draft.original), invalid());
        draft.arguments()?;
        **current = draft;
        Ok(())
    }

    #[cfg(feature = "test-support")]
    pub fn test_signature(params: lsp::CodeActionParams, info: Value) -> Result<Self> {
        signature_form(
            Arc::new(Origin {
                server_id: lsp::LanguageServerId(0),
                params,
            }),
            info,
        )
    }
}

pub(super) fn signature_form(origin: Arc<Origin>, info: Value) -> Result<Form> {
    let method = text(&info["methodName"])?;
    let modifier = info["modifier"].as_str().context(incomplete())?;
    let handle = text(&info["methodIdentifier"])?;
    let source = origin
        .params
        .text_document
        .uri
        .to_file_path()
        .ok()
        .context(incomplete())?;
    let file = source
        .file_name()
        .and_then(|name| name.to_str())
        .context(incomplete())?;
    ensure!(
        identifier(method)
            && handle
                .split_once(&format!("{{{file}["))
                .and_then(|(_, part)| part.split('~').nth(1))
                == Some(method),
        incomplete()
    );
    let original = array(&info["parameters"])?;
    ensure!(
        original.len() <= SignatureDraft::MAX_PARAMETERS,
        incomplete()
    );
    let mut parameters = Vec::with_capacity(original.len());
    for (index, param) in original.iter().enumerate() {
        let name = text(&param["name"])?;
        ensure!(
            identifier(name) && param["originalIndex"] == index,
            incomplete()
        );
        parameters.push(SignatureParameter {
            original_index: Some(index),
            parameter_type: text(&param["type"])?.into(),
            name: name.into(),
            default_value: param["defaultValue"]
                .as_str()
                .filter(|value| valid_field(value))
                .context(incomplete())?
                .into(),
        });
    }
    for exception in array(&info["exceptions"])? {
        text(&exception["type"])?;
        text(&exception["typeHandleIdentifier"])?;
    }
    let draft = SignatureDraft {
        name: method.into(),
        visibility: modifier.into(),
        return_type: text(&info["returnType"])?.into(),
        parameters,
        original: Arc::new(info),
    };
    ensure!(draft.validation_error().is_none(), incomplete());
    Ok(Form::new(origin, Operation::Signature(Box::new(draft))))
}

// Reject separators outside nested type arguments, calls and literals. JDT remains
// responsible for Java expression syntax, name resolution and assignability.
fn single_value(value: &str) -> bool {
    let mut closing = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in value.chars() {
        if let Some(end) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == end {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '<' => closing.push('>'),
            '[' => closing.push(']'),
            '(' => closing.push(')'),
            '>' | ']' | ')' if closing.pop() != Some(ch) => return false,
            ';' | '{' | '}' | '\\' | '/' => return false,
            ',' if closing.is_empty() => return false,
            _ => {}
        }
    }
    closing.is_empty() && quote.is_none()
}

fn valid_field(value: &str) -> bool {
    value.len() <= MAX_FIELD && !value.chars().any(char::is_control)
}

fn java_type(value: &str) -> bool {
    !value.is_empty()
        && !value.contains("..")
        && value
            .chars()
            .all(|ch| ch.is_alphanumeric() || "_$.,<>?[] ".contains(ch))
        && single_value(value)
}

impl SignatureDraft {
    pub const MAX_PARAMETERS: usize = 255;

    pub fn is_constructor(&self) -> bool {
        let name = self.original["methodName"].as_str().unwrap_or_default();
        self.original["returnType"] == "void"
            && self.original["methodIdentifier"]
                .as_str()
                .is_some_and(|handle| handle.contains(&format!("[{name}~{name}")))
    }

    pub fn preview(&self) -> String {
        let mut parts = Vec::new();
        if !self.visibility.is_empty() {
            parts.push(self.visibility.as_str());
        }
        if !self.is_constructor() {
            parts.push(self.return_type.trim());
        }
        parts.push(self.name.trim());
        let parameters = self
            .parameters
            .iter()
            .map(|row| format!("{} {}", row.parameter_type.trim(), row.name.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let mut signature = format!("{}({parameters})", parts.join(" "));
        if let Some(exceptions) = self.original["exceptions"].as_array()
            && !exceptions.is_empty()
        {
            signature.push_str(" throws ");
            signature.push_str(
                &exceptions
                    .iter()
                    .filter_map(|exception| exception["type"].as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        signature
    }

    pub fn validation_error(&self) -> Option<(SignatureField, &'static str)> {
        use SignatureField::*;
        let constructor = self.is_constructor();
        if !valid_field(&self.name)
            || !identifier(self.name.trim())
            || (constructor && self.original["methodName"] != self.name.trim())
        {
            return Some((Name, t("Enter a valid Java method name.")));
        }
        if !matches!(
            self.visibility.as_str(),
            "" | "public" | "protected" | "private"
        ) {
            return Some((Visibility, invalid()));
        }
        if !valid_field(&self.return_type)
            || !java_type(self.return_type.trim())
            || (constructor && self.return_type.trim() != "void")
        {
            return Some((ReturnType, t("Enter a valid Java return type.")));
        }
        if self.parameters.len() > Self::MAX_PARAMETERS {
            return Some((ParameterType(Self::MAX_PARAMETERS), invalid()));
        }
        let mut indices = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut length = 0;
        for (index, row) in self.parameters.iter().enumerate() {
            let ty = row.parameter_type.trim();
            let base = ty.strip_suffix("...").unwrap_or(ty).trim_end();
            if !valid_field(&row.parameter_type) || !java_type(base) || base == "void" {
                return Some((
                    ParameterType(index),
                    t("Enter a valid Java parameter type."),
                ));
            }
            if ty.ends_with("...") && index + 1 != self.parameters.len() {
                return Some((
                    ParameterType(index),
                    t("Move the variable arguments parameter to the end."),
                ));
            }
            if !valid_field(&row.name) || !identifier(row.name.trim()) {
                return Some((
                    ParameterName(index),
                    t("Enter a valid Java parameter name."),
                ));
            }
            if !names.insert(row.name.trim()) {
                return Some((ParameterName(index), t("Parameter names must be unique.")));
            }
            if !valid_field(&row.default_value) {
                return Some((DefaultValue(index), t("Invalid default value")));
            }
            // Keep the original aggregate input budget even though cells are now independent.
            length += row.parameter_type.len() + row.name.len() + 1;
            if index > 0 {
                length += 2;
            }
            if let Some(original_index) = row.original_index {
                let Some(original) = self.original["parameters"].get(original_index) else {
                    return Some((ParameterType(index), invalid()));
                };
                if !indices.insert(original_index) {
                    return Some((ParameterType(index), invalid()));
                }
                if original["defaultValue"] != row.default_value {
                    return Some((DefaultValue(index), invalid()));
                }
                length += 2 + (original_index + 1).to_string().len();
            } else {
                let value = row.default_value.trim();
                if value.is_empty() {
                    return Some((
                        DefaultValue(index),
                        t("Enter a default value for existing calls."),
                    ));
                }
                if !single_value(value) {
                    return Some((DefaultValue(index), t("Invalid default value")));
                }
                length += 3 + row.default_value.len();
            }
            if length > MAX_FIELD {
                return Some((ParameterType(index), t("The parameter list is too long.")));
            }
        }
        None
    }

    pub(super) fn arguments(&self) -> Result<Value> {
        if let Some((_, message)) = self.validation_error() {
            bail!(message);
        }
        let info = self.original.as_ref();
        let original = array(&info["parameters"])?;
        let mut parameters = Vec::with_capacity(self.parameters.len());
        for row in &self.parameters {
            let mut parameter = match row.original_index {
                Some(index) => original.get(index).context(invalid())?.clone(),
                None => json!({"originalIndex": -1, "defaultValue": row.default_value.trim()}),
            };
            parameter["type"] = json!(row.parameter_type.trim());
            parameter["name"] = json!(row.name.trim());
            parameters.push(parameter);
        }
        let name = self.name.trim();
        let return_type = self.return_type.trim();
        ensure!(
            info["methodName"] != name
                || info["modifier"] != self.visibility
                || info["returnType"] != return_type
                || original != parameters,
            t("No changes")
        );
        // JDT's last flag only adds a blank confirmation annotation. Luma always
        // previews the complete WorkspaceEdit and asks before committing it.
        Ok(json!([
            info["methodIdentifier"],
            false,
            name,
            self.visibility,
            return_type,
            parameters,
            info["exceptions"],
            false
        ]))
    }
}
